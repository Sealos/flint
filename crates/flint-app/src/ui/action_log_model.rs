//! How the Action Log screen says an entry ([`flint_core::action_log`]): plain text, no views.

// module-tests: action_log_tests.rs

use flint_core::action_log::{Action, DryRun, Entry, Outcome, Rollout};
use flint_core::display::{ClusterNames, single_line};
use jiff::Timestamp;
use jiff::tz::TimeZone;

use super::recordings_model::{clock, shown_name};

/// How an entry's end reads at a glance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// It went through.
    Fine,
    /// Nothing was changed, or not everything, or Flint cannot say.
    Warning,
    /// The cluster refused it, or what it started failed.
    Failed,
}

/// What was done: "Scale from 1 to 3".
pub fn action_text(action: &Action) -> String {
    match action {
        Action::Apply {
            creates: Some(true),
        } => "Create".into(),
        Action::Apply { .. } => "Apply YAML".into(),
        Action::Delete => "Delete".into(),
        Action::Scale {
            from: Some(from),
            to,
        } => format!("Scale from {from} to {to}"),
        Action::Scale { from: None, to } => format!("Scale to {to}"),
        Action::RolloutRestart => "Restart".into(),
        Action::Cordon => "Cordon".into(),
        Action::Uncordon => "Uncordon".into(),
        Action::Drain {
            delete_emptydir_data,
            force,
        } => match (delete_emptydir_data, force) {
            (false, false) => "Drain".into(),
            (true, false) => "Drain, deleting emptyDir data".into(),
            (false, true) => "Drain, with pods nothing recreates".into(),
            (true, true) => "Drain, deleting emptyDir data, with pods nothing recreates".into(),
        },
        Action::PauseAutoscaler => "Pause autoscaler".into(),
        Action::HoldAutoscaler { replicas } => format!("Hold autoscaler at {replicas}"),
        Action::ResumeAutoscaler => "Resume autoscaler".into(),
        Action::ProtectNode => "Protect from Karpenter disruption".into(),
        Action::UnprotectNode => "Remove Karpenter protection".into(),
        Action::RefreshExternalSecret => "Refresh".into(),
        Action::SuspendCronJob => "Suspend".into(),
        Action::ResumeCronJob => "Resume".into(),
        Action::TriggerCronJob { job } => format!("Trigger, as Job {job}"),
        Action::UndoRollout {
            from_revision,
            to_revision,
        } => format!("Undo rollout, from revision {from_revision} to {to_revision}"),
    }
}

/// The object as a row names it: "deployments.apps web in shop".
pub fn object_text(entry: &Entry) -> String {
    match &entry.namespace {
        Some(namespace) => format!("{} {} in {namespace}", entry.kind, entry.name),
        None => format!("{} {}", entry.kind, entry.name),
    }
}

/// The cluster as a row names it, with its place in a fleet run.
pub fn cluster_text(entry: &Entry, names: &ClusterNames) -> String {
    let name = shown_name(names, &entry.cluster);
    match &entry.fleet {
        Some(fleet) => format!("{name} (fleet, {} of {})", fleet.turn, fleet.of),
        None => name,
    }
}

fn outcome_word(outcome: &Outcome) -> (&'static str, Tone) {
    match outcome {
        Outcome::Done => ("Done", Tone::Fine),
        Outcome::Altered => ("Stored differently", Tone::Warning),
        Outcome::Partial { .. } => ("Partly done", Tone::Warning),
        Outcome::NotSent { .. } => ("Not sent", Tone::Warning),
        Outcome::Skipped { .. } => ("Skipped", Tone::Warning),
        Outcome::Unclear { .. } => ("Unclear", Tone::Failed),
        Outcome::Failed { .. } => ("Failed", Tone::Failed),
    }
}

fn rollout_word(rollout: Rollout) -> (&'static str, Tone) {
    match rollout {
        Rollout::RolledOut => ("Rolled out", Tone::Fine),
        Rollout::NothingToFollow => ("Nothing to follow", Tone::Fine),
        Rollout::Failed => ("Rollout failed", Tone::Failed),
        Rollout::TimedOut => ("Rollout not done in time", Tone::Failed),
        Rollout::NotChecked => ("Rollout not checked", Tone::Warning),
        Rollout::Superseded => ("Changed again before it rolled out", Tone::Warning),
        Rollout::Held => ("Rollout held", Tone::Warning),
        Rollout::NotAwaited => ("Rollout not awaited", Tone::Warning),
    }
}

/// The word a row opens with: how the write ended or, once it was stored, how its rollout did.
pub fn status(entry: &Entry) -> (&'static str, Tone) {
    match (&entry.outcome, entry.rollout) {
        (Outcome::Done, Some(Rollout::NothingToFollow)) => outcome_word(&entry.outcome),
        (Outcome::Done, Some(rollout)) => rollout_word(rollout),
        (outcome, _) => outcome_word(outcome),
    }
}

/// How a screen reader reads a row.
pub fn row_label(entry: &Entry, names: &ClusterNames, today: Timestamp, zone: &TimeZone) -> String {
    format!(
        "{}: {} {} on {}, {}",
        status(entry).0,
        action_text(&entry.action),
        object_text(entry),
        cluster_text(entry, names),
        time_text(entry, today, zone),
    )
}

/// When it ended, with the date when it is not `today`'s.
pub fn time_text(entry: &Entry, today: Timestamp, zone: &TimeZone) -> String {
    clock(entry.at.as_millisecond(), today, zone)
}

fn why(outcome: &Outcome) -> Option<&str> {
    match outcome {
        Outcome::NotSent { why }
        | Outcome::Failed { why }
        | Outcome::Unclear { why }
        | Outcome::Skipped { why } => Some(why),
        Outcome::Partial { why } => why.as_deref(),
        Outcome::Done | Outcome::Altered => None,
    }
}

fn outcome_text(entry: &Entry) -> String {
    let word = outcome_word(&entry.outcome).0;
    match (&entry.outcome, why(&entry.outcome)) {
        (Outcome::NotSent { .. }, Some(why)) => format!("{word}, nothing was changed: {why}"),
        (Outcome::Unclear { .. }, Some(why)) => {
            format!("{word}, it may or may not have been changed: {why}")
        }
        (_, Some(why)) => format!("{word}: {why}"),
        (Outcome::Altered, None) => {
            format!("{word}: the cluster accepted it and stored something else than was reviewed")
        }
        (_, None) => word.to_owned(),
    }
}

/// Everything an entry says, as a label and its text. `all` is the whole log: it tells whether
/// every member of a fleet run has an entry.
pub fn details(
    entry: &Entry,
    all: &[Entry],
    names: &ClusterNames,
    zone: &TimeZone,
) -> Vec<(&'static str, String)> {
    let at = entry.at.to_zoned(zone.clone());
    let mut rows = vec![
        ("Time", at.strftime("%Y-%m-%d %H:%M:%S %Z").to_string()),
        ("Action", action_text(&entry.action)),
        ("Object", object_text(entry)),
    ];
    if let Some(uid) = &entry.uid {
        rows.push(("UID", uid.clone()));
    }
    rows.push(("Cluster", names.exact(&entry.cluster)));
    if let Some(server) = &entry.server {
        rows.push(("Server", single_line(server)));
    }
    if let Some(identity) = &entry.identity {
        let user = identity.user.as_deref().map(single_line);
        let signed_in = identity.signed_in_as.as_deref().map(single_line);
        if let Some(text) = match (user, signed_in) {
            (Some(user), Some(name)) => Some(format!("{user}, signed in as {name}")),
            (Some(user), None) => Some(user),
            (None, Some(name)) => Some(format!("signed in as {name}")),
            (None, None) => None,
        } {
            rows.push(("Kubeconfig user", text));
        }
    }
    rows.push((
        "Dry run",
        match entry.dry_run {
            DryRun::Accepted => "Accepted by the cluster",
            DryRun::Refused => "Refused at review",
            DryRun::NotRun => "None for this action",
        }
        .to_owned(),
    ));
    rows.push(("Outcome", outcome_text(entry)));
    if let Some(drain) = &entry.drain {
        rows.push((
            "Pods",
            format!(
                "{} evicted, {} left, {} not tried, {} still terminating",
                drain.evicted, drain.blocked, drain.not_tried, drain.terminating
            ),
        ));
    }
    match entry.rollout {
        Some(rollout) => rows.push(("Rollout", rollout_word(rollout).0.to_owned())),
        None if entry.rolls_out => rows.push((
            "Rollout",
            "No result: it is still being followed, or Flint stopped following it".to_owned(),
        )),
        None => {}
    }
    if let Some(fleet) = &entry.fleet {
        let logged = all
            .iter()
            .filter(|other| other.fleet.as_ref().is_some_and(|f| f.run == fleet.run))
            .count();
        let mut text = format!("Cluster {} of {}", fleet.turn, fleet.of);
        let missing = fleet.of.saturating_sub(logged);
        if missing > 0 {
            text.push_str(&format!(
                ". {missing} of them {} no entry: the run is still going, Flint quit during it, \
                 or the entries are no longer kept",
                if missing == 1 { "has" } else { "have" }
            ));
        }
        rows.push(("Fleet run", text));
    }
    rows
}

/// The name an export is suggested under.
pub fn export_name(now: Timestamp, zone: &TimeZone) -> String {
    let day = now.to_zoned(zone.clone());
    format!("flint-actions-{}.jsonl", day.strftime("%Y-%m-%d"))
}

/// "1 entry", "12 entries".
pub fn entry_count(count: usize) -> String {
    match count {
        1 => "1 entry".to_owned(),
        n => format!("{n} entries"),
    }
}
