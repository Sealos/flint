//! Watching a cluster set as one unit: which members "Watch Set" turns Keep Watching on for, which
//! it leaves alone and why, and the words the set bar shows for each member's watch, sign-in and
//! alert state.
//!
//! Watching a set is the per-cluster Keep Watching, once per member: each member keeps its own
//! entry, and its own background sign-in consent. A member whose sign-in runs a command and that
//! was never given consent is skipped, and the summary says so: watching the set grants nothing.

use std::collections::BTreeMap;

use flint_core::ClusterId;
use flint_core::keep_watching::{
    BackgroundSignIn, KeepWatchView, KeepWatching, MAX_WATCHED_CLUSTERS,
};

use super::keep_watching;

/// What "Watch Set" does for each member.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct WatchPlan {
    /// Members to turn Keep Watching on for, each at the definition its view showed: the core
    /// refuses any whose definition changed since.
    pub(super) turn_on: Vec<(ClusterId, u64)>,
    /// Members already kept watching, for this session or as saved.
    pub(super) already: Vec<ClusterId>,
    /// Members left as they are, and why.
    pub(super) skipped: Vec<(ClusterId, String)>,
}

/// Why a member whose sign-in runs a command is not turned on by watching its set.
pub(super) const NEEDS_OWN_CONSENT: &str = "its sign-in runs a command, which needs its own consent: turn on Keep Watching from the cluster";

/// How many clusters are kept watching now, as the core counts them toward
/// [`MAX_WATCHED_CLUSTERS`]: the session's choice where one is set, else the saved one.
pub(super) fn kept_count(views: &BTreeMap<ClusterId, KeepWatchView>) -> usize {
    views
        .values()
        .filter(|view| view.session.unwrap_or(view.saved))
        .count()
}

/// What watching a set of `members` does, by each member's keep-watching view. `Err` refuses the
/// whole set when turning on the members it can would pass [`MAX_WATCHED_CLUSTERS`]: no member
/// is turned on then, rather than some of them.
pub(super) fn plan(
    members: &[&str],
    views: &BTreeMap<ClusterId, KeepWatchView>,
) -> Result<WatchPlan, String> {
    let mut plan = WatchPlan::default();
    for &member in members {
        let Some(view) = views.get(member) else {
            plan.skipped
                .push((member.to_owned(), "it isn't read yet".to_owned()));
            continue;
        };
        match decide(view) {
            Decision::On(definition) => plan.turn_on.push((member.to_owned(), definition)),
            Decision::Already => plan.already.push(member.to_owned()),
            Decision::Skip(why) => plan.skipped.push((member.to_owned(), why)),
        }
    }
    let kept = kept_count(views);
    if !plan.turn_on.is_empty() && kept + plan.turn_on.len() > MAX_WATCHED_CLUSTERS {
        return Err(format!(
            "Watching this set would keep {} clusters watched. Flint can keep watching at most \
             {MAX_WATCHED_CLUSTERS}. Turn some off first.",
            kept + plan.turn_on.len()
        ));
    }
    Ok(plan)
}

enum Decision {
    On(u64),
    Already,
    Skip(String),
}

fn decide(view: &KeepWatchView) -> Decision {
    match view.session {
        Some(true) => return Decision::Already,
        Some(false) => {
            return Decision::Skip(
                "it is paused for this session: change it from the cluster".to_owned(),
            );
        }
        None => {}
    }
    if view.saved || view.status != KeepWatching::Off {
        return Decision::Already;
    }
    if let Some(why) = &view.refusal {
        return Decision::Skip(why.trim_end_matches('.').to_owned());
    }
    match view.sign_in {
        // Never given consent, or consent this click can't give: watching the set grants none.
        BackgroundSignIn::Off => return Decision::Skip(NEEDS_OWN_CONSENT.to_owned()),
        BackgroundSignIn::NotNeeded | BackgroundSignIn::Unavailable | BackgroundSignIn::On => {}
    }
    match view.definition {
        Some(definition) => Decision::On(definition),
        None => Decision::Skip("it can't be kept watched yet".to_owned()),
    }
}

/// Whether "Watch Set" has anything left to turn on or to explain: false once every member is
/// kept watching.
pub(super) fn offered(plan: &Result<WatchPlan, String>) -> bool {
    match plan {
        Ok(plan) => !plan.turn_on.is_empty() || !plan.skipped.is_empty(),
        Err(_) => true,
    }
}

/// What the set bar says once "Watch Set" ran: how many members it turned on, and each member it
/// left alone with why. `name` gives a member's shown name.
pub(super) fn summary(plan: &WatchPlan, name: impl Fn(&str) -> String) -> String {
    let mut text = match (plan.turn_on.len(), plan.already.len()) {
        (0, 0) => "Watching no member of this set.".to_owned(),
        (0, _) => "Every member it can watch is already watched.".to_owned(),
        (1, _) => format!("Keep Watching turned on for {}.", name(&plan.turn_on[0].0)),
        (n, _) => format!("Keep Watching turned on for {n} members."),
    };
    for (member, why) in &plan.skipped {
        text.push_str(&format!(" {} skipped: {why}.", name(member)));
    }
    text
}

/// The set bar's words for a member: its watch state, then its background sign-in when that is
/// on, then whether it posts alerts. `alerts` is whether it posts desktop alerts now.
pub(super) fn member_state(view: Option<&KeepWatchView>, alerts: bool) -> String {
    let watch = view
        .and_then(keep_watching::session_badge)
        .unwrap_or_else(|| "not watched".to_owned());
    let mut parts = vec![watch];
    if view.is_some_and(|view| view.sign_in == BackgroundSignIn::On) {
        parts.push("background sign-in on".to_owned());
    }
    parts.push(if alerts { "alerts on" } else { "alerts off" }.to_owned());
    parts.join(" · ")
}

#[cfg(test)]
#[path = "set_watch_tests.rs"]
mod tests;
