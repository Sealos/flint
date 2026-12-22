//! Watching a cluster set as one unit: which members "Watch Set" asks the core to keep watching,
//! which it leaves alone and why, the note the set bar shows for it, and the words the set bar
//! shows for each member's watch, sign-in and alert state.
//!
//! Watching a set is the saved Keep Watching of each member: each member keeps its own entry, and
//! its own background sign-in consent. A member whose sign-in runs a command and that was never
//! given consent is skipped, and the note says so: watching the set grants nothing. The core
//! decides the rest ([`flint_core::CoreHandle::watch_set`]): each member still as the set
//! admitted it, the cap over the whole set, and one settings write, or none.

use std::collections::{BTreeMap, BTreeSet};

use flint_core::ClusterId;
use flint_core::keep_watching::{
    BackgroundSignIn, KeepWatchView, KeepWatching, MAX_WATCHED_CLUSTERS, SetWatchOutcome,
};

use super::clusters::Coverage;
use super::set_members::MemberCause;

/// What "Watch Set" asks for each member.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct WatchPlan {
    /// Members to ask the core to keep watching, each as the set admitted it.
    pub(super) turn_on: Vec<ClusterId>,
    /// Members kept watching and watching now, for this session or as saved.
    pub(super) already: Vec<ClusterId>,
    /// Members left as they are, and why.
    pub(super) skipped: Vec<(ClusterId, String)>,
}

/// Why a member whose sign-in runs a command is not turned on by watching its set.
pub(super) const NEEDS_OWN_CONSENT: &str = "its sign-in runs a command, which needs its own consent: turn on Keep Watching from the cluster";

/// Why a member kept watching whose sign-in runs a command without consent is not watching.
pub(super) const KEPT_NEEDS_CONSENT: &str = "it is kept watching, but its sign-in runs a command that needs its own consent: turn on its background sign-in from the cluster";

/// What watching a set of `members` asks, by each member's keep-watching view. Only a hint of
/// what the core decides: it checks each member again, and the cap over the whole set.
pub(super) fn plan(members: &[&str], views: &BTreeMap<ClusterId, KeepWatchView>) -> WatchPlan {
    let mut plan = WatchPlan::default();
    for &member in members {
        let Some(view) = views.get(member) else {
            plan.skipped
                .push((member.to_owned(), "it isn't read yet".to_owned()));
            continue;
        };
        match decide(view) {
            Decision::On => plan.turn_on.push(member.to_owned()),
            Decision::Already => plan.already.push(member.to_owned()),
            Decision::Skip(why) => plan.skipped.push((member.to_owned(), why)),
        }
    }
    plan
}

enum Decision {
    On,
    Already,
    Skip(String),
}

fn decide(view: &KeepWatchView) -> Decision {
    if view.session == Some(false) {
        return Decision::Skip(
            "it is paused for this session: change it from the cluster".to_owned(),
        );
    }
    let kept = view.session.unwrap_or(view.saved);
    if kept || view.status != KeepWatching::Off {
        // Kept, but only "watching" is watching: the others say what it waits for.
        return match view.status {
            KeepWatching::Watching => Decision::Already,
            KeepWatching::NeedsConfirming => Decision::Skip(KEPT_NEEDS_CONSENT.to_owned()),
            KeepWatching::SignInNeeded => Decision::Skip(
                "it is kept watching, but needs a sign-in: sign it in from the cluster".to_owned(),
            ),
            KeepWatching::Paused => Decision::Skip(
                "it is kept watching, but paused while a kubeconfig file that defines it can't \
                 be read"
                    .to_owned(),
            ),
            KeepWatching::Off => Decision::Skip(format!(
                "it is kept watching, but past the {MAX_WATCHED_CLUSTERS} clusters Flint \
                 watches at once"
            )),
        };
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
        Some(_) => Decision::On,
        None => Decision::Skip("it can't be kept watched yet".to_owned()),
    }
}

/// Whether "Watch Set" has anything left to turn on or to explain: false once every member is
/// kept watching and watching.
pub(super) fn offered(plan: &WatchPlan) -> bool {
    !plan.turn_on.is_empty() || !plan.skipped.is_empty()
}

/// What the set bar says for "Watch Set": while the core has not answered (`outcome: None`),
/// that it is turning members on; then the core's answer, which members were saved and which
/// refused and why; and each member skipped, with why. `name` gives a member's shown name.
pub(super) fn note(
    plan: &WatchPlan,
    outcome: Option<&SetWatchOutcome>,
    name: impl Fn(&str) -> String,
) -> String {
    let members = |ids: &[ClusterId]| match ids {
        [one] => name(one),
        many => format!("{} members", many.len()),
    };
    let mut text = match outcome {
        None => format!("Turning on Keep Watching for {}…", members(&plan.turn_on)),
        Some(outcome) => match (&outcome.not_written, outcome.saved.as_slice()) {
            (Some(why), _) => format!("Nothing was saved: {}.", why.trim_end_matches('.')),
            (None, []) if plan.turn_on.is_empty() && plan.skipped.is_empty() => {
                "Every member is already watched.".to_owned()
            }
            (None, []) => "No member was turned on.".to_owned(),
            (None, saved) => format!("Keep Watching turned on for {}.", members(saved)),
        },
    };
    if let Some(outcome) = outcome {
        for (member, why) in &outcome.refused {
            text.push_str(&format!(
                " {} not saved: {}.",
                name(member),
                why.trim_end_matches('.')
            ));
        }
    }
    for (member, why) in &plan.skipped {
        text.push_str(&format!(" {} skipped: {why}.", name(member)));
    }
    text
}

/// What of a member a "Watch Set" note depends on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Standing {
    /// Kept watching, by the session's choice or the saved one.
    pub(super) kept: bool,
    /// Paused for this session, or while a kubeconfig file can't be read.
    pub(super) paused: bool,
    /// No longer the context the set admitted.
    pub(super) changed: bool,
}

impl Standing {
    pub(super) fn of(view: Option<&KeepWatchView>, changed: bool) -> Self {
        Standing {
            kept: view.is_some_and(|view| view.session.unwrap_or(view.saved)),
            paused: view.is_some_and(|view| {
                view.session == Some(false) || view.status == KeepWatching::Paused
            }),
            changed,
        }
    }
}

/// The set bar's note for "Watch Set", until a member it names is turned off, paused or changed
/// after it was made: then it no longer says what is so, and goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct WatchNote {
    pub(super) text: String,
    /// Each member's standing when it was made.
    made: BTreeMap<ClusterId, Standing>,
    /// The members seen kept watching since. A member the core just saved may not show as kept
    /// yet; once it has, its turning off makes the note stale.
    seen_kept: BTreeSet<ClusterId>,
}

impl WatchNote {
    pub(super) fn new(text: String, now: BTreeMap<ClusterId, Standing>) -> Self {
        let seen_kept = kept(&now);
        WatchNote {
            text,
            made: now,
            seen_kept,
        }
    }

    /// Whether it still says what is so, with each member's standing `now`: false once a member
    /// seen kept watching is no longer, or one is paused or changed that was not.
    pub(super) fn holds(&mut self, now: &BTreeMap<ClusterId, Standing>) -> bool {
        for (member, standing) in now {
            let made = self.made.get(member).copied().unwrap_or_default();
            if (standing.paused && !made.paused)
                || (standing.changed && !made.changed)
                || (!standing.kept && self.seen_kept.contains(member))
            {
                return false;
            }
        }
        self.seen_kept.extend(kept(now));
        true
    }
}

fn kept(standing: &BTreeMap<ClusterId, Standing>) -> BTreeSet<ClusterId> {
    standing
        .iter()
        .filter(|(_, s)| s.kept)
        .map(|(id, _)| id.clone())
        .collect()
}

/// The set bar's words for a member no longer the context the set admitted.
pub(super) const MEMBER_CHANGED: &str = "changed since the set opened";

/// The set bar's words for a member: its state as the core's store says it, then, while it is
/// followed, its background sign-in when that is on and whether it posts alerts. Only a member
/// `kept` watching in the background is said to be watched: the set's own feed, which ends when
/// the set closes, is "live while open". `unread` is what a feed that has no current values says
/// instead ("starting", "unavailable"). `session` is its choice for this session, if one is set;
/// `alerts` is whether it posts desktop alerts now.
pub(super) fn member_state(
    coverage: &Coverage,
    session: Option<bool>,
    kept: bool,
    unread: Option<&str>,
    sign_in_on: bool,
    alerts: bool,
) -> String {
    if matches!(coverage, Coverage::NotWatched | Coverage::Idle) {
        return "not watched".to_owned();
    }
    let mut parts = Vec::new();
    let fed = matches!(
        coverage,
        Coverage::Watching { .. } | Coverage::Reconnecting { .. }
    );
    if fed {
        let reconnecting = matches!(coverage, Coverage::Reconnecting { .. });
        if let Some(word) = unread.or(reconnecting.then_some("reconnecting…")) {
            parts.push(word.to_owned());
        }
        if kept {
            parts.push(super::keep_watching::for_session("kept watching", session));
        } else if parts.is_empty() {
            parts.push("live while open".to_owned());
        }
    } else {
        parts.push(super::home::state_word(coverage, session));
    }
    if sign_in_on {
        parts.push("background sign-in on".to_owned());
    }
    parts.push(if alerts { "alerts on" } else { "alerts off" }.to_owned());
    parts.join(" · ")
}

/// What a member whose rows the set can't show says instead of being live, if `cause` keeps
/// them off the screen. A member kept watching is still read in the background.
pub(super) fn unread_word(cause: Option<MemberCause>) -> Option<&'static str> {
    Some(match cause? {
        MemberCause::SignIn => super::keep_watching::SIGN_IN_NEEDED,
        MemberCause::Paused | MemberCause::Provisional => "paused",
        MemberCause::Removed
        | MemberCause::Moved
        | MemberCause::Failed(_)
        | MemberCause::Disconnected
        | MemberCause::Changed => "unavailable",
    })
}

/// What the set bar says beside "Watch Set" about the members, by shown name, that only the open
/// set reads: closing it ends their checks. `None` with none.
pub(super) fn close_note(only_while_open: &[String]) -> Option<String> {
    let who = match only_while_open {
        [] => return None,
        [one] => one.clone(),
        many => format!("{} members not kept watching", many.len()),
    };
    Some(format!("Closing the set stops checking {who}"))
}

#[cfg(test)]
#[path = "set_watch_tests.rs"]
mod tests;
