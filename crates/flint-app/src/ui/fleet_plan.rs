//! What a fleet action on a cluster set says (#705, #450, UP-100, UP-101): the per-member plan
//! its one confirmation shows, and the per-member results as the run goes.
//!
//! Only wording and bookkeeping: what runs, and where, is decided by the core's fleet engine
//! ([`flint_core::fleet`]) and the write gate it asks for every member. A member this module
//! calls refused is never sent, and one it calls acting is still refused at its turn if the gate
//! says so.

use std::time::Duration;

use flint_core::display::single_line;
use flint_core::fleet::{
    FleetAction, FleetObject, FleetPreview, FleetResult, FleetSkip, FleetStatus, RolloutFailure,
    wait_text,
};
use flint_core::redact::server_origin;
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
    /// The person took it out: it gets no request either.
    Unchosen,
}

/// Why a member the person took out is left out, wherever they did.
pub(in crate::ui) const UNCHOSEN: &str = "you left it out";

/// One member's line of the plan, in run order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::ui) struct PlanLine {
    pub cluster: String,
    /// As the cluster is called on screen.
    pub shown: String,
    /// Its API server, without a path or credentials, if it was asked for a review.
    pub server: Option<String>,
    pub verdict: Verdict,
}

impl PlanLine {
    pub(in crate::ui) fn acts(&self) -> bool {
        matches!(self.verdict, Verdict::Acts { .. })
    }

    /// Why nothing is sent there, if nothing is.
    fn out(&self) -> Option<&str> {
        match &self.verdict {
            Verdict::Acts { .. } => None,
            Verdict::Refused(why) => Some(why),
            Verdict::Unchosen => Some(UNCHOSEN),
        }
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
                (Some((_, why)), _) if why == UNCHOSEN => Verdict::Unchosen,
                (Some((_, why)), _) => Verdict::Refused(why.clone()),
                (None, None) => Verdict::Refused("it was not reviewed".to_owned()),
                (None, Some(entry)) => match entry.refusal() {
                    Some(error) => Verdict::Refused(error_text(error)),
                    None if !entry.will_run() => Verdict::Unchosen,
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
                server: entry.map(|entry| single_line(&server_origin(entry.server()))),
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

/// The lines a fleet confirmation always keeps on show: the object.
fn pinned_lines(object: &FleetObject) -> Vec<String> {
    let mut lines = Vec::new();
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

/// What every acting member's change says, when all of several say the same: the plan says it once.
fn shared_change(acting: &[&PlanLine]) -> Option<String> {
    let mut said = acting.iter().map(|line| match &line.verdict {
        Verdict::Acts { change, .. } => change.join(" "),
        Verdict::Refused(_) | Verdict::Unchosen => String::new(),
    });
    let first = said.next().filter(|first| !first.is_empty())?;
    (acting.len() > 1 && said.all(|other| other == first)).then_some(first)
}

/// One member as the plan draws it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::ui) struct PlanRow {
    pub cluster: String,
    pub shown: String,
    /// Its place in the run, from 1; `None` for one left out.
    pub place: Option<usize>,
    pub server: Option<String>,
    /// What only this member's change does, or why it is left out. Empty when the plan says it
    /// once for all.
    pub change: String,
    /// What to know before confirming, on this member alone.
    pub warnings: Vec<String>,
    /// The start of an apply's dry-run diff.
    pub diff: Vec<String>,
    /// Says how much of the diff is not in `diff`, if anything is.
    pub cut: Option<String>,
    /// Left out though nobody asked for that: it was refused.
    pub refused: bool,
}

impl PlanRow {
    /// The row in words, a line each.
    pub(in crate::ui) fn lines(&self) -> Vec<String> {
        let mut lines = vec![match self.change.is_empty() {
            true => self.shown.clone(),
            false => format!("{}: {}", self.shown, self.change),
        }];
        lines.extend(self.server.iter().map(|s| format!("  Server: {s}")));
        lines.extend(self.warnings.iter().map(|w| format!("  {w}")));
        lines.extend(self.diff.iter().map(|d| format!("    {d}")));
        lines.extend(self.cut.iter().map(|c| format!("    {c}")));
        lines
    }
}

/// A fleet action as its one confirmation shows it: who acts, in which order, who is left out and
/// why, and where the run ends. It decides nothing: the run is made to follow it.
#[derive(Debug, Clone)]
pub(in crate::ui) struct Plan {
    pub action: FleetAction,
    pub object: FleetObject,
    /// How long the run waits for each member's rollout, if it waits for one.
    pub wait: Option<Duration>,
    /// Every member, in run order.
    pub lines: Vec<PlanLine>,
    /// The members as they were planned: the order of those not put first.
    order: Vec<String>,
    pause: bool,
}

impl Plan {
    pub(in crate::ui) fn new(
        action: FleetAction,
        object: FleetObject,
        wait: Option<Duration>,
        lines: Vec<PlanLine>,
    ) -> Self {
        Plan {
            action,
            object,
            wait,
            order: lines.iter().map(|line| line.cluster.clone()).collect(),
            lines,
            pause: false,
        }
    }

    fn acting(&self) -> Vec<&PlanLine> {
        self.lines.iter().filter(|line| line.acts()).collect()
    }

    /// The clusters it writes, in run order.
    pub(in crate::ui) fn runs_on(&self) -> Vec<String> {
        let acting = self.acting().into_iter();
        acting.map(|line| line.cluster.clone()).collect()
    }

    /// Whether there is an order to choose, and a cluster to pause after: with one, there is not.
    pub(in crate::ui) fn has_order(&self) -> bool {
        self.acting().len() > 1
    }

    /// Whether the run ends after its first cluster.
    pub(in crate::ui) fn pauses(&self) -> bool {
        self.pause && self.has_order()
    }

    pub(in crate::ui) fn toggle_pause(&mut self) {
        self.pause = !self.pause;
    }

    /// Puts `cluster` first, and the others back in the order they were planned in. One that does
    /// not act cannot go first.
    pub(in crate::ui) fn put_first(&mut self, cluster: &str) {
        if !self.lines.iter().any(|l| l.cluster == cluster && l.acts()) {
            return;
        }
        let order = &self.order;
        self.lines.sort_by_key(|line| {
            let place = order.iter().position(|c| *c == line.cluster);
            (line.cluster != cluster, place)
        });
    }

    /// Every member as the plan draws it, each with its place in the run. They stay in the order
    /// they were planned in, whichever goes first: a row never moves from under the pointer, so a
    /// second click asks for the same cluster again.
    pub(in crate::ui) fn rows(&self) -> Vec<PlanRow> {
        let shared = shared_change(&self.acting());
        let runs_on = self.runs_on();
        self.order
            .iter()
            .filter_map(|cluster| self.lines.iter().find(|line| line.cluster == *cluster))
            .map(|line| {
                let mut row = PlanRow {
                    cluster: line.cluster.clone(),
                    shown: line.shown.clone(),
                    place: None,
                    server: line.server.clone(),
                    change: line
                        .out()
                        .map(|why| format!("left out: {why}"))
                        .unwrap_or_default(),
                    warnings: Vec::new(),
                    diff: Vec::new(),
                    cut: None,
                    refused: matches!(line.verdict, Verdict::Refused(_)),
                };
                if let Verdict::Acts {
                    change,
                    warnings,
                    blast,
                    diff,
                    ..
                } = &line.verdict
                {
                    let at = runs_on.iter().position(|cluster| *cluster == line.cluster);
                    row.place = at.map(|at| at + 1);
                    if shared.is_none() {
                        row.change = change.join(" ");
                    }
                    row.warnings = blast.iter().chain(warnings).cloned().collect();
                    row.diff = diff.iter().take(DIFF_SHOWN).cloned().collect();
                    row.cut = diff_cut(diff).map(|more| {
                        format!(
                            "… {} not shown here. View Full Diff shows them all.",
                            line_count(more)
                        )
                    });
                }
                row
            })
            .collect()
    }

    /// How the run goes, before any cluster is named: one at a time, what it waits for and how
    /// long, and what a failure leaves behind; then what is the same on every cluster.
    pub(in crate::ui) fn intro(&self) -> Vec<String> {
        let acting = self.acting();
        let one = acting.len() == 1;
        let mut lines = vec![match (self.wait, one) {
            (Some(wait), false) => format!(
                "Runs on one cluster at a time, in this order. Waits for each cluster's rollout, \
                 up to {}, before the next. A failure stops the rest; clusters already changed \
                 stay changed.",
                wait_text(wait)
            ),
            (Some(wait), true) => format!(
                "Waits for its rollout, up to {}. If that fails, the cluster stays changed.",
                wait_text(wait)
            ),
            (None, _) if self.action == FleetAction::Delete => {
                let asks = "Flint asks for the deletion and does not wait for removal: an object \
                            held by a finalizer may stay.";
                match one {
                    true => asks.to_owned(),
                    false => format!(
                        "Runs on one cluster at a time, in this order. {asks} A failure stops \
                         the rest; deletions already requested stay requested."
                    ),
                }
            }
            (None, false) => "Runs on one cluster at a time, in this order. There is no rollout \
                              to wait for. A failure stops the rest; clusters already changed \
                              stay changed."
                .to_owned(),
            (None, true) => "There is no rollout to wait for.".to_owned(),
        }];
        lines.extend(shared_change(&acting).map(|said| format!("On each cluster: {said}")));
        lines.extend(unscaled_lines(&acting));
        lines
    }

    /// Which members the run writes, in order, and where it ends if not after the last.
    pub(in crate::ui) fn order_text(&self) -> String {
        let acting = self.acting();
        let names: Vec<&str> = acting.iter().map(|line| line.shown.as_str()).collect();
        let text = match names.split_first() {
            Some((first, rest)) if self.pauses() => format!(
                "Runs on: {first}, then pauses. Not in this run: {}. Continue reviews the rest \
                 again, and asks again.",
                rest.join(", ")
            ),
            _ => format!("Runs on: {}", names.join(", ")),
        };
        single_line(&text)
    }

    /// The one confirmation, in words: how it runs, a row per member, acting or refused and why,
    /// then the members it runs on and the object. With no member to act on it only says why, and
    /// has nothing to confirm. Returns the text and how many of its last lines are pinned.
    pub(in crate::ui) fn dialog(&self) -> (DialogText, usize) {
        let acting = self.acting().len();
        if acting == 0 {
            let choice = FleetChoice::from(&self.action);
            return (nothing_to_run(choice, &self.object, &self.lines), 0);
        }
        let name = confirm::title_name(&single_line(&self.object.name));
        // As it is drawn: the order leads, and the sentence after it goes by it.
        let mut text = vec![self.order_text()];
        text.extend(self.intro());
        text.push(String::new());
        text.extend(self.rows().iter().flat_map(PlanRow::lines));
        text.push(String::new());
        let pinned = pinned_lines(&self.object);
        let count = pinned.len();
        text.extend(pinned);
        let (runs_on, then) = match self.pauses() {
            true => (1, ", then pause"),
            false => (acting, ""),
        };
        let dialog = DialogText {
            title: format!(
                "{} on {runs_on} of {}{then}?",
                doing(&self.action, &name),
                clusters(self.lines.len())
            ),
            text: text.join("\n"),
            ok: format!("{} on {}", verb(&self.action), title_clusters(runs_on)),
            cancel: "Cancel".to_owned(),
            id: "fleet-plan-description",
            // It opens by itself once every member was reviewed, and runs on several clusters: an
            // Enter meant for something else must not start it.
            default_cancel: true,
        };
        (dialog, count)
    }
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
        .map(|line| match line.out() {
            Some(why) => format!("{}: left out: {why}", line.shown),
            None => format!("{}: left out", line.shown),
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
                Verdict::Unchosen => (format!("left out: {UNCHOSEN}"), false),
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

/// What a run does, for its results and the strip to say.
#[derive(Debug, Clone)]
pub(in crate::ui) struct RunAbout {
    pub action: FleetAction,
    pub object: FleetObject,
    pub wait: Option<Duration>,
    /// It ends after its first cluster.
    pub pause: bool,
}

impl From<&Plan> for RunAbout {
    fn from(plan: &Plan) -> Self {
        RunAbout {
            action: plan.action.clone(),
            object: plan.object.clone(),
            wait: plan.wait,
            pause: plan.pauses(),
        }
    }
}

impl RunAbout {
    fn name(&self) -> String {
        confirm::title_name(&single_line(&self.object.name))
    }

    /// The object, a line for each part, as a plan pins it.
    pub(in crate::ui) fn pinned(&self) -> Vec<String> {
        pinned_lines(&self.object)
    }

    /// The whole object: "deployments.apps web in namespace demo".
    fn object_text(&self) -> String {
        let object = &self.object;
        let place = match &object.namespace {
            Some(namespace) => format!(" in namespace {namespace}"),
            None => String::new(),
        };
        single_line(&format!("{} {}{place}", object.kind, object.name))
    }

    fn is_delete(&self) -> bool {
        self.action == FleetAction::Delete
    }

    /// The title while it goes ("Restarting web on 3 clusters").
    pub(in crate::ui) fn going(&self, lines: &[ResultLine]) -> String {
        let name = self.name();
        let doing = match &self.action {
            FleetAction::Scale { to } => format!("Scaling {name} to {to}"),
            FleetAction::ApplyYaml { .. } => format!("Applying YAML to {name}"),
            FleetAction::Delete => format!("Deleting {name}"),
            _ => format!("Restarting {name}"),
        };
        let acting = lines.iter().filter(|l| !l.earlier && !l.outcome.left_out());
        let acting = clusters(acting.count());
        match self.pause {
            true => format!("{doing} on 1 of {acting}, then pausing"),
            false => format!("{doing} on {acting}"),
        }
    }

    /// The title once it has ended: how, then what was done and on how many of all its clusters. What
    /// is not known to have been done, or was done otherwise, is not counted as done.
    fn done(&self, lines: &[ResultLine], stopped: bool) -> String {
        let count = |f: fn(&Outcome) -> bool| lines.iter().filter(|l| f(&l.outcome)).count();
        let (maybe, altered) = (count(Outcome::maybe_written), count(Outcome::altered));
        let how = if altered > 0
            || count(|o| matches!(o, Outcome::Failed(_) | Outcome::RolloutFailed(_))) > 0
        {
            "Failed"
        } else if maybe > 0 {
            "Unclear"
        } else if count(|o| matches!(o, Outcome::RolloutUnconfirmed(_) | Outcome::Unknown { .. }))
            > 0
        {
            "Not confirmed"
        } else if stopped {
            "Stopped"
        } else if paused(lines) {
            "Paused"
        } else if ended_badly(lines, stopped) {
            "Incomplete"
        } else {
            "Finished"
        };
        let name = self.name();
        let did = match &self.action {
            FleetAction::Scale { to } => format!("scaled {name} to {to}"),
            FleetAction::ApplyYaml { .. } => format!("applied YAML to {name}"),
            FleetAction::Delete => format!("requested deletion of {name}"),
            _ => format!("restarted {name}"),
        };
        let mut title = format!(
            "{how}: {did}{} on {} of {}",
            if maybe > 0 { ", confirmed" } else { "" },
            count(Outcome::written),
            clusters(lines.len())
        );
        if maybe > 0 {
            title.push_str(&format!(", {maybe} {}", self.maybe_words()));
        }
        if altered > 0 {
            title.push_str(&format!(", {altered} {ALTERED}"));
        }
        title
    }

    /// What is said of a cluster that may or may not have taken its write.
    fn maybe_words(&self) -> &'static str {
        match self.is_delete() {
            true => "may have been deleted",
            false => "may have changed",
        }
    }

    /// What the strip names once it has ended: "Restart of deployments.apps web in namespace demo".
    fn what(&self) -> String {
        let object = self.object_text();
        match &self.action {
            FleetAction::Scale { to } => format!("Scale to {to} of {object}"),
            FleetAction::ApplyYaml { .. } => format!("Apply YAML to {object}"),
            FleetAction::Delete => format!("Delete of {object}"),
            _ => format!("Restart of {object}"),
        }
    }
}

/// What is said of a cluster that took the write and stored something else.
const ALTERED: &str = "changed otherwise than asked";

/// Whether the run ended at its pause.
pub(in crate::ui) fn paused(lines: &[ResultLine]) -> bool {
    lines.iter().any(|l| l.outcome == Outcome::NotTried(PAUSED))
}

/// What the results say under their lines: while the run goes, how it goes and how it stops; once
/// it has ended, only what its end leaves behind.
pub(in crate::ui) fn run_notes(
    about: &RunAbout,
    lines: &[ResultLine],
    finished: bool,
    stopped: bool,
) -> Vec<String> {
    if !finished {
        return vec![
            match about.wait {
                Some(wait) => format!(
                    "One cluster at a time, each waiting for its rollout to finish, up to {}; \
                     the first failure stops the rest.",
                    wait_text(wait)
                ),
                None if about.is_delete() => "One cluster at a time, without waiting for \
                                              removal; the first failure stops the rest."
                    .to_owned(),
                None => "One cluster at a time; the first failure stops the rest.".to_owned(),
            },
            "Closing this only hides it: Show Fleet Run Report opens it again.".to_owned(),
            "It stops before the next cluster once you stop it, a cluster's connection changes \
             or this window closes."
                .to_owned(),
        ];
    }
    let any = |f: fn(&Outcome) -> bool| lines.iter().any(|l| f(&l.outcome));
    let maybe = any(Outcome::maybe_written);
    let touched = maybe || any(Outcome::written) || any(Outcome::altered);
    let mut notes = Vec::new();
    if about.is_delete() && touched {
        notes.push(
            "Flint did not wait for removal: an object held by a finalizer may still be there."
                .to_owned(),
        );
    }
    if ended_badly(lines, stopped) && touched {
        notes.push(match about.is_delete() {
            true => "Deletions already requested stay requested.".to_owned(),
            false => "Clusters already changed stay changed.".to_owned(),
        });
    }
    if maybe {
        notes.push(
            "Look at a cluster that may have changed before anything else is done there: Flint \
             does not send its change again."
                .to_owned(),
        );
    }
    if paused(lines) {
        notes.push(
            "Continue reviews the rest again, as they are by then, and asks again before \
             anything is written there."
                .to_owned(),
        );
    }
    notes
}

/// What the results dialog says: its title and, as its label, the whole report, whose last lines,
/// as many as the second value, are the object. The rest is drawn by its content.
pub(in crate::ui) fn run_dialog(
    about: &RunAbout,
    lines: &[ResultLine],
    finished: bool,
    stopped: Option<&str>,
) -> (DialogText, usize) {
    let title = match finished {
        true => about.done(lines, stopped.is_some()),
        false => about.going(lines),
    };
    let mut text = Vec::new();
    if finished {
        text.push(summary(about, lines, stopped));
    }
    let current = current(lines, finished);
    let rows = lines.iter().enumerate();
    text.extend(rows.map(|(i, line)| line.text(current == Some(i))));
    text.extend(run_notes(about, lines, finished, stopped.is_some()));
    let pinned = about.pinned();
    let count = pinned.len();
    text.push(String::new());
    text.extend(pinned);
    let dialog = DialogText {
        title,
        text: text.join("\n"),
        ok: "Close".to_owned(),
        cancel: String::new(),
        id: "fleet-run-description",
        default_cancel: false,
    };
    (dialog, count)
}

/// How one member's part of a run stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::ui) enum Outcome {
    /// Its turn has not come.
    Waiting,
    /// The run pauses before it: it gets no turn in this run.
    AfterPause,
    /// Changed, and the run waits for its rollout.
    RollingOut,
    Done,
    /// The cluster accepted the delete. Whether the object is gone is not known.
    DeletionRequested,
    /// Changed, and its rollout finished.
    RolledOut,
    /// Changed, but the run stopped before its rollout finished.
    NotAwaited,
    /// Its write was refused: nothing changed.
    Failed(String),
    /// Its write failed without a clear answer, so it may have been changed.
    MaybeChanged(String),
    /// Changed, but its rollout failed.
    RolloutFailed(String),
    /// Changed, but whether it rolled out is not known.
    RolloutUnconfirmed(String),
    /// Changed otherwise than reviewed.
    Altered(String),
    /// Left out by the plan, and why.
    Refused(String),
    /// Left out by the person.
    Unchosen,
    /// Its turn never came, and why.
    NotTried(&'static str),
    /// The run ended without saying how this member did, and what is known.
    Unknown {
        changed: bool,
        why: &'static str,
    },
}

impl Outcome {
    /// Whether the cluster is known to have taken its write as reviewed, however its rollout went.
    fn written(&self) -> bool {
        match self {
            Outcome::RollingOut
            | Outcome::Done
            | Outcome::DeletionRequested
            | Outcome::RolledOut
            | Outcome::NotAwaited
            | Outcome::RolloutFailed(_)
            | Outcome::RolloutUnconfirmed(_) => true,
            Outcome::Unknown { changed, .. } => *changed,
            Outcome::Waiting
            | Outcome::AfterPause
            | Outcome::Altered(_)
            | Outcome::Failed(_)
            | Outcome::MaybeChanged(_)
            | Outcome::Refused(_)
            | Outcome::Unchosen
            | Outcome::NotTried(_) => false,
        }
    }

    /// Whether the cluster may have taken its write, which nothing confirmed.
    fn maybe_written(&self) -> bool {
        matches!(
            self,
            Outcome::MaybeChanged(_) | Outcome::Unknown { changed: false, .. }
        )
    }

    /// Whether the cluster took its write and stored something else.
    fn altered(&self) -> bool {
        matches!(self, Outcome::Altered(_))
    }

    /// Whether it stopped the run.
    pub(in crate::ui) fn failed(&self) -> bool {
        matches!(
            self,
            Outcome::Failed(_)
                | Outcome::MaybeChanged(_)
                | Outcome::RolloutFailed(_)
                | Outcome::RolloutUnconfirmed(_)
                | Outcome::Altered(_)
        )
    }

    /// Whether the plan had it left out.
    fn left_out(&self) -> bool {
        matches!(self, Outcome::Refused(_) | Outcome::Unchosen)
    }

    /// Whether nothing more is to be known or done about it.
    pub(in crate::ui) fn ended_well(&self) -> bool {
        matches!(
            self,
            Outcome::Done | Outcome::DeletionRequested | Outcome::RolledOut
        )
    }
}

/// One member's line of the results.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::ui) struct ResultLine {
    pub cluster: String,
    pub shown: String,
    pub outcome: Outcome,
    /// How it ended in the run this one continues: this run does not touch it.
    pub earlier: bool,
}

impl ResultLine {
    /// The line in words. `current`: it is this member's turn.
    pub(in crate::ui) fn text(&self, current: bool) -> String {
        format!("{}: {}", self.shown, self.says(current))
    }

    /// What it says after the member's name.
    pub(in crate::ui) fn says(&self, current: bool) -> String {
        let said = outcome_text(&self.outcome, current);
        match self.earlier {
            true => format!("{said} (in the earlier run)"),
            false => said,
        }
    }
}

/// The lines of a run that continues the ended one of `ended`: how each cluster ended there, for
/// those this one does not run again, then `lines`. A report then covers every cluster of both.
pub(in crate::ui) fn continued(ended: &[ResultLine], lines: Vec<ResultLine>) -> Vec<ResultLine> {
    let again = |line: &&ResultLine| lines.iter().all(|new| new.cluster != line.cluster);
    let mut all: Vec<ResultLine> = ended.iter().filter(again).cloned().collect();
    for line in &mut all {
        line.earlier = true;
    }
    all.extend(lines);
    all
}

/// Says of each member after the first that acts that the run pauses before it.
pub(in crate::ui) fn pause_after_first(lines: &mut [ResultLine]) {
    let acting = lines.iter_mut().filter(|l| l.outcome == Outcome::Waiting);
    for line in acting.skip(1) {
        line.outcome = Outcome::AfterPause;
    }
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
                Verdict::Unchosen => Outcome::Unchosen,
            },
            earlier: false,
        })
        .collect()
}

/// Records how `result`'s member ended. A member the plan left out keeps why.
pub(in crate::ui) fn record(lines: &mut [ResultLine], result: &FleetResult) {
    let Some(line) = lines
        .iter_mut()
        .find(|l| !l.earlier && l.cluster == result.cluster)
    else {
        return;
    };
    line.outcome = match &result.status {
        FleetStatus::Done => Outcome::Done,
        FleetStatus::DeletionRequested => Outcome::DeletionRequested,
        FleetStatus::WaitingForRollout => Outcome::RollingOut,
        FleetStatus::RolledOut => Outcome::RolledOut,
        FleetStatus::RolloutNotAwaited => Outcome::NotAwaited,
        FleetStatus::Unclear(error) => {
            Outcome::MaybeChanged(maybe_changed_text(&error_text(error)))
        }
        FleetStatus::Failed(error) => Outcome::Failed(error_text(error)),
        FleetStatus::RolloutFailed(failure) => rollout_failure(failure),
        // The cluster's key names: on one line, escaped like the controller's words.
        FleetStatus::Altered(why) => Outcome::Altered(single_line(why)),
        FleetStatus::Skipped(FleetSkip::AfterFailure) => {
            Outcome::NotTried("not tried: an earlier cluster failed")
        }
        FleetStatus::Skipped(
            FleetSkip::Cancelled | FleetSkip::ConnectionChanged(_) | FleetSkip::ConnectionEnded(_),
        ) => Outcome::NotTried(STOPPED),
        FleetStatus::Skipped(FleetSkip::Paused) => Outcome::NotTried(PAUSED),
        FleetStatus::Skipped(FleetSkip::NotStarted) => {
            Outcome::NotTried("not tried: a failed cluster was not left out")
        }
        FleetStatus::Skipped(FleetSkip::Dropped) => match &line.outcome {
            Outcome::Refused(_) | Outcome::Unchosen => return,
            _ => Outcome::Refused("left out".to_owned()),
        },
        // A status this version does not know: never reported as done.
        _ => Outcome::Unknown {
            changed: false,
            why: "Flint can't tell how this cluster ended",
        },
    };
}

/// `why` a write got no clear answer, with that it may have been made all the same.
fn maybe_changed_text(why: &str) -> String {
    match why.contains("may or may not have applied") {
        true => why.to_owned(),
        false => format!("{why}; the change may or may not have applied"),
    }
}

/// How a member whose change was made ended when its rollout did not finish. The controller's words
/// come from the cluster, so they are shown on one line, with anything that draws misleadingly
/// escaped.
fn rollout_failure(failure: &RolloutFailure) -> Outcome {
    match failure {
        RolloutFailure::Failed(_) => Outcome::RolloutFailed(single_line(&failure.to_string())),
        // Not the write's wording: the change was made, only the check of it failed.
        RolloutFailure::Unread(error) => Outcome::RolloutUnconfirmed(format!(
            "it could not be checked: {}",
            single_line(&error.to_string())
        )),
        other => Outcome::RolloutUnconfirmed(single_line(&other.to_string())),
    }
}

/// What a result line says after the member's name. `current` is the member whose turn it is.
pub(in crate::ui) fn outcome_text(outcome: &Outcome, current: bool) -> String {
    match outcome {
        Outcome::Waiting if current => "running…".to_owned(),
        Outcome::Waiting => "waiting".to_owned(),
        Outcome::AfterPause => "not in this run: it pauses before this cluster".to_owned(),
        Outcome::RollingOut => "waiting for rollout…".to_owned(),
        Outcome::Done => "done".to_owned(),
        Outcome::DeletionRequested => "deletion requested".to_owned(),
        Outcome::RolledOut => "rolled out".to_owned(),
        Outcome::NotAwaited => {
            "changed; the run was stopped before its rollout finished".to_owned()
        }
        Outcome::Failed(why) | Outcome::MaybeChanged(why) => format!("failed: {why}"),
        Outcome::RolloutFailed(why) => format!("changed, then failed: {why}"),
        Outcome::RolloutUnconfirmed(why) => {
            format!("changed; its rollout is not confirmed: {why}")
        }
        Outcome::Altered(why) => format!("changed, but not as reviewed: {why}"),
        Outcome::Refused(why) => format!("left out: {why}"),
        Outcome::Unchosen => format!("left out: {UNCHOSEN}"),
        Outcome::NotTried(why) | Outcome::Unknown { why, .. } => (*why).to_owned(),
    }
}

/// The lines once the run has ended. A member it never told the end of is not reported as done
/// or as not tried: what is known of it is said, no more.
pub(in crate::ui) fn ended(lines: &mut [ResultLine]) {
    for line in lines {
        line.outcome = match line.outcome {
            Outcome::Waiting | Outcome::AfterPause => Outcome::Unknown {
                changed: false,
                why: "Flint can't tell whether this cluster was changed",
            },
            Outcome::RollingOut => Outcome::Unknown {
                changed: true,
                why: "changed; Flint can't tell whether its rollout finished",
            },
            _ => continue,
        };
    }
}

/// What a member the run was stopped before says.
const STOPPED: &str = "not tried: the run was stopped";

/// What a member after the run's pause says.
const PAUSED: &str = "not tried: the run paused after its first cluster";

/// Whether a stop changed how the run ended: it kept a member from its turn, or ended a rollout
/// wait. A stop asked for while the last member ran, and that ended anyway, did neither.
pub(in crate::ui) fn stop_took_effect(lines: &[ResultLine]) -> bool {
    lines
        .iter()
        .filter(|l| !l.earlier)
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

/// How the run ended, its outcome first: how many of all its clusters were written, then each that
/// did not end well, counted ("1 of 5 changed, 4 left out."), and why it stopped, if it did.
pub(in crate::ui) fn summary(
    about: &RunAbout,
    lines: &[ResultLine],
    stopped: Option<&str>,
) -> String {
    // What is known of a written one: an apply can change nothing, and a delete was only asked for.
    let what = match about.action {
        FleetAction::Delete => "deletions requested",
        FleetAction::ApplyYaml { .. } => "applied",
        FleetAction::Scale { .. } => "scaled",
        _ => "changed",
    };
    let count = |f: fn(&Outcome) -> bool| lines.iter().filter(|l| f(&l.outcome)).count();
    let maybe = count(Outcome::maybe_written);
    // With a cluster nobody knows of, the count is of those known, and says so.
    let what = if maybe > 0 { "confirmed" } else { what };
    let parts = [
        (maybe, about.maybe_words()),
        (count(Outcome::altered), ALTERED),
        (count(|o| matches!(o, Outcome::Failed(_))), "failed"),
        (
            count(|o| matches!(o, Outcome::RolloutFailed(_))),
            "rollout failed",
        ),
        (
            count(|o| matches!(o, Outcome::RolloutUnconfirmed(_))),
            "rollout not confirmed",
        ),
        (count(|o| *o == Outcome::NotAwaited), "rollout not awaited"),
        (
            count(|o| matches!(o, Outcome::Unknown { changed: true, .. })),
            "rollout unknown",
        ),
        (count(|o| matches!(o, Outcome::NotTried(_))), "not tried"),
        (count(|o| matches!(o, Outcome::Refused(_))), "left out"),
        (count(|o| *o == Outcome::Unchosen), "left out by you"),
    ];
    let mut said = format!("{} of {} {what}", count(Outcome::written), lines.len());
    for (n, what) in parts.iter().filter(|(n, _)| *n > 0) {
        said.push_str(&format!(", {n} {what}"));
    }
    match stopped {
        Some(why) => format!("{said}. Stopped: {why}."),
        None if paused(lines) => format!("{said}. Paused after the first cluster."),
        None => format!("{said}."),
    }
}

/// Whether a run's end needs a look: it was stopped, or a member did not get what was asked for and
/// the person did not leave it out themselves.
pub(in crate::ui) fn ended_badly(lines: &[ResultLine], stopped: bool) -> bool {
    stopped
        || lines
            .iter()
            .any(|l| !l.outcome.ended_well() && l.outcome != Outcome::Unchosen)
}

/// What the window's strip says of a fleet run: where it is, or, its outcome first, how it ended.
pub(in crate::ui) fn strip_text(
    about: &RunAbout,
    lines: &[ResultLine],
    finished: bool,
    stopped: Option<&str>,
) -> String {
    if finished {
        return format!("{} {}.", summary(about, lines, stopped), about.what());
    }
    let title = about.going(lines);
    if let Some(why) = stopped {
        return format!("{title}: stopping after the current cluster ({why})…");
    }
    // This run's own clusters: not those of the one it continues, nor those after its pause.
    let own =
        |l: &&ResultLine| !l.earlier && !l.outcome.left_out() && l.outcome != Outcome::AfterPause;
    let acting = lines.iter().filter(own).count();
    let ended = lines
        .iter()
        .filter(own)
        .filter(|l| !matches!(l.outcome, Outcome::Waiting | Outcome::RollingOut))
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
