use std::collections::BTreeMap;

use super::super::alert_reach::{Alerting, Silence};
use flint_core::keep_watching::{
    BackgroundSignIn, KeepWatchView, KeepWatching, MAX_WATCHED_CLUSTERS, SetWatchOutcome,
};

use super::*;

fn off(sign_in: BackgroundSignIn) -> KeepWatchView {
    KeepWatchView {
        status: KeepWatching::Off,
        may_need_browser: false,
        waiting_turn: false,
        feed_up: false,
        connect_failure: None,
        retry_at: None,
        sign_in,
        command: None,
        shown_sign_in: None,
        definition: Some(7),
        refusal: None,
        session: None,
        saved: false,
        route: None,
        grant_route: Some("https://a.invalid".to_owned()),
        credential: None,
    }
}

fn watching() -> KeepWatchView {
    KeepWatchView {
        status: KeepWatching::Watching,
        saved: true,
        ..off(BackgroundSignIn::NotNeeded)
    }
}

fn views(entries: &[(&str, KeepWatchView)]) -> BTreeMap<ClusterId, KeepWatchView> {
    entries
        .iter()
        .map(|(id, view)| ((*id).to_owned(), view.clone()))
        .collect()
}

#[test]
fn a_member_that_runs_nothing_is_asked_for() {
    let views = views(&[("a", off(BackgroundSignIn::NotNeeded)), ("b", watching())]);
    let plan = plan(&["a", "b"], &views);
    assert_eq!(plan.turn_on, vec!["a".to_owned()]);
    assert_eq!(plan.already, vec!["b".to_owned()]);
    assert!(plan.skipped.is_empty());
}

#[test]
fn a_member_whose_sign_in_runs_a_command_without_consent_is_skipped() {
    let views = views(&[
        ("plugin", off(BackgroundSignIn::Off)),
        ("token", off(BackgroundSignIn::NotNeeded)),
    ]);
    let plan = plan(&["plugin", "token"], &views);
    assert_eq!(plan.turn_on, vec!["token".to_owned()]);
    assert_eq!(
        plan.skipped,
        vec![("plugin".to_owned(), NEEDS_OWN_CONSENT.to_owned())]
    );
}

#[test]
fn a_refused_or_unread_member_is_skipped_with_why() {
    let refused = KeepWatchView {
        refusal: Some("\"r\" is disconnected. Select it to connect first.".to_owned()),
        ..off(BackgroundSignIn::NotNeeded)
    };
    let undefined = KeepWatchView {
        definition: None,
        ..off(BackgroundSignIn::NotNeeded)
    };
    let views = views(&[("r", refused), ("u", undefined)]);
    let plan = plan(&["r", "u", "missing"], &views);
    assert!(plan.turn_on.is_empty());
    let why: Vec<&str> = plan.skipped.iter().map(|(_, why)| why.as_str()).collect();
    assert_eq!(
        why,
        [
            "\"r\" is disconnected. Select it to connect first",
            "it can't be kept watched yet",
            "it isn't read yet",
        ]
    );
}

#[test]
fn a_choice_for_the_session_is_left_alone() {
    let on = KeepWatchView {
        session: Some(true),
        status: KeepWatching::Watching,
        ..off(BackgroundSignIn::NotNeeded)
    };
    let paused = KeepWatchView {
        session: Some(false),
        saved: true,
        ..off(BackgroundSignIn::NotNeeded)
    };
    let views = views(&[("on", on), ("paused", paused)]);
    let plan = plan(&["on", "paused"], &views);
    assert!(plan.turn_on.is_empty());
    assert_eq!(plan.already, vec!["on".to_owned()]);
    assert_eq!(plan.skipped.len(), 1);
    assert_eq!(plan.skipped[0].0, "paused");
}

// A member kept watching that is not watching is skipped and named, with what it waits for, so
// the button stays and the note says what to do.
#[test]
fn a_kept_member_that_is_not_watching_is_skipped_with_why() {
    let kept = |status| KeepWatchView {
        status,
        ..watching()
    };
    let views = views(&[
        ("confirm", kept(KeepWatching::NeedsConfirming)),
        ("sign-in", kept(KeepWatching::SignInNeeded)),
        ("paused", kept(KeepWatching::Paused)),
        ("past-cap", kept(KeepWatching::Off)),
    ]);
    let plan = plan(&["confirm", "sign-in", "paused", "past-cap"], &views);
    assert!(plan.turn_on.is_empty() && plan.already.is_empty());
    assert_eq!(plan.skipped[0].1, KEPT_NEEDS_CONSENT);
    assert!(plan.skipped[0].1.contains("background sign-in"));
    assert!(plan.skipped[1].1.contains("needs a sign-in"));
    assert!(plan.skipped[2].1.contains("paused"));
    assert!(
        plan.skipped[3]
            .1
            .contains(&MAX_WATCHED_CLUSTERS.to_string())
    );
    assert!(offered(&plan));
}

#[test]
fn the_note_says_it_is_asking_then_what_the_core_did() {
    let plan = WatchPlan {
        turn_on: vec!["a".to_owned(), "b".to_owned()],
        already: vec![],
        skipped: vec![("c".to_owned(), NEEDS_OWN_CONSENT.to_owned())],
    };
    let name = |id: &str| format!("<{id}>");
    assert_eq!(
        note(&plan, None, name),
        format!("Turning on Keep Watching for 2 members… <c> skipped: {NEEDS_OWN_CONSENT}.")
    );
    let outcome = SetWatchOutcome {
        saved: vec!["a".to_owned()],
        refused: vec![(
            "b".to_owned(),
            "\"b\" changed since this set opened. Open the set again.".to_owned(),
        )],
        not_written: None,
    };
    assert_eq!(
        note(&plan, Some(&outcome), name),
        format!(
            "Keep Watching turned on for <a>. <b> not saved: \"b\" changed since this set \
             opened. Open the set again. <c> skipped: {NEEDS_OWN_CONSENT}."
        )
    );
    let two = SetWatchOutcome {
        saved: vec!["a".to_owned(), "b".to_owned()],
        ..SetWatchOutcome::default()
    };
    assert!(note(&plan, Some(&two), name).starts_with("Keep Watching turned on for 2 members."));
}

#[test]
fn the_note_says_when_nothing_was_saved_and_why() {
    let plan = WatchPlan {
        turn_on: vec!["a".to_owned()],
        ..WatchPlan::default()
    };
    let cap = SetWatchOutcome {
        not_written: Some(flint_core::keep_watching::too_many_watched()),
        ..SetWatchOutcome::default()
    };
    let text = note(&plan, Some(&cap), str::to_owned);
    assert!(text.starts_with("Nothing was saved: Flint can keep watching at most"));
    let unwritable = SetWatchOutcome {
        not_written: Some("settings.toml must be fixed before keep watching can change".into()),
        ..SetWatchOutcome::default()
    };
    assert!(note(&plan, Some(&unwritable), str::to_owned).contains("settings.toml"));
    assert_eq!(
        note(
            &WatchPlan::default(),
            Some(&SetWatchOutcome::default()),
            str::to_owned
        ),
        "Every member is already watched."
    );
}

#[test]
fn watch_set_is_offered_until_every_member_is_watched() {
    let done = WatchPlan {
        already: vec!["a".to_owned()],
        ..WatchPlan::default()
    };
    assert!(!offered(&done));
    let skipped = WatchPlan {
        skipped: vec![("a".to_owned(), "why".to_owned())],
        ..WatchPlan::default()
    };
    assert!(offered(&skipped));
}

fn standing(entries: &[(&str, Standing)]) -> BTreeMap<ClusterId, Standing> {
    entries
        .iter()
        .map(|(id, s)| ((*id).to_owned(), *s))
        .collect()
}

const KEPT: Standing = Standing {
    kept: true,
    paused: false,
    changed: false,
};
const NOT_KEPT: Standing = Standing {
    kept: false,
    paused: false,
    changed: false,
};

// The note goes once a member it names is turned off, paused or changed after it was made; a
// member just saved that does not show as kept yet does not make it stale.
#[test]
fn the_note_goes_stale_when_a_member_is_turned_off_paused_or_changed() {
    let mut made = WatchNote::new("n".into(), standing(&[("a", NOT_KEPT), ("b", NOT_KEPT)]));
    assert!(made.holds(&standing(&[("a", NOT_KEPT), ("b", NOT_KEPT)])));
    assert!(made.holds(&standing(&[("a", KEPT), ("b", NOT_KEPT)])));
    assert!(
        !made.holds(&standing(&[("a", NOT_KEPT), ("b", NOT_KEPT)])),
        "a turned off"
    );

    let paused = Standing {
        paused: true,
        ..KEPT
    };
    let mut note = WatchNote::new("n".into(), standing(&[("a", KEPT)]));
    assert!(!note.holds(&standing(&[("a", paused)])));

    let changed = Standing {
        changed: true,
        ..NOT_KEPT
    };
    let mut note = WatchNote::new("n".into(), standing(&[("a", NOT_KEPT)]));
    assert!(!note.holds(&standing(&[("a", changed)])));

    // Paused or changed already when it was made: that is what it says.
    let mut note = WatchNote::new("n".into(), standing(&[("a", paused), ("b", changed)]));
    assert!(note.holds(&standing(&[("a", paused), ("b", changed)])));
}

#[test]
fn a_members_state_names_alerts_only_while_it_is_watched() {
    use super::Coverage;
    use flint_core::cluster_status::FeedSource;
    let watching = Coverage::Watching {
        source: FeedSource::Kept,
    };
    assert_eq!(
        member_state(
            &Coverage::NotWatched,
            None,
            false,
            Alerting::Off { own: false }
        ),
        "not watched"
    );
    assert_eq!(
        member_state(&Coverage::Idle, None, false, Alerting::On),
        "not watched",
        "alerts on for an unwatched member says nothing"
    );
    assert_eq!(
        member_state(&watching, None, false, Alerting::On),
        "watching · alerts on"
    );
    assert_eq!(
        member_state(&watching, None, true, Alerting::On),
        "watching · background sign-in on · alerts on"
    );
    assert_eq!(
        member_state(
            &watching,
            None,
            false,
            Alerting::But(Silence::Blocked("checks are failing"))
        ),
        "watching · alerts on, but checks are failing"
    );
    let confirm = Coverage::NeedsSignIn {
        may_need_browser: false,
        confirming: true,
        waiting_for: None,
    };
    assert_eq!(
        member_state(&confirm, None, false, Alerting::But(Silence::SignIn)),
        "sign-in needed · alerts on, but not now"
    );
}

// #1261: a member the sidebar and Home say can't be reached, or that waits its turn, says so on
// the set bar too, never "watching".
#[test]
fn a_members_state_is_the_stores() {
    use super::Coverage;
    let unreachable = Coverage::Unreachable {
        reason: flint_core::SafeErrorText::reduced("refused"),
        retry_at: None,
    };
    assert_eq!(
        member_state(
            &unreachable,
            None,
            false,
            Alerting::But(Silence::Unavailable)
        ),
        "can't reach · alerts on, but not now"
    );
    assert_eq!(
        member_state(
            &Coverage::WaitingTurn,
            Some(true),
            false,
            Alerting::Off { own: false }
        ),
        "waiting to connect · this session · alerts off"
    );
}
