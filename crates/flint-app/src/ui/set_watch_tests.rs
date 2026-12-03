use std::collections::BTreeMap;

use flint_core::keep_watching::{
    BackgroundSignIn, KeepWatchView, KeepWatching, MAX_WATCHED_CLUSTERS,
};

use super::*;

fn off(sign_in: BackgroundSignIn) -> KeepWatchView {
    KeepWatchView {
        status: KeepWatching::Off,
        may_need_browser: false,
        waiting_turn: false,
        sign_in,
        command: None,
        shown_sign_in: None,
        definition: Some(7),
        refusal: None,
        session: None,
        saved: false,
        route: None,
        grant_route: Some("https://a.invalid".to_owned()),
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
fn a_member_that_runs_nothing_is_turned_on_at_its_definition() {
    let views = views(&[("a", off(BackgroundSignIn::NotNeeded)), ("b", watching())]);
    let plan = plan(&["a", "b"], &views).unwrap();
    assert_eq!(plan.turn_on, vec![("a".to_owned(), 7)]);
    assert_eq!(plan.already, vec!["b".to_owned()]);
    assert!(plan.skipped.is_empty());
}

#[test]
fn a_member_whose_sign_in_runs_a_command_without_consent_is_skipped() {
    let views = views(&[
        ("plugin", off(BackgroundSignIn::Off)),
        ("token", off(BackgroundSignIn::NotNeeded)),
    ]);
    let plan = plan(&["plugin", "token"], &views).unwrap();
    assert_eq!(plan.turn_on, vec![("token".to_owned(), 7)]);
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
    let plan = plan(&["r", "u", "missing"], &views).unwrap();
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
        ..off(BackgroundSignIn::NotNeeded)
    };
    let paused = KeepWatchView {
        session: Some(false),
        saved: true,
        ..off(BackgroundSignIn::NotNeeded)
    };
    let views = views(&[("on", on), ("paused", paused)]);
    let plan = plan(&["on", "paused"], &views).unwrap();
    assert!(plan.turn_on.is_empty());
    assert_eq!(plan.already, vec!["on".to_owned()]);
    assert_eq!(plan.skipped.len(), 1);
    assert_eq!(plan.skipped[0].0, "paused");
}

#[test]
fn the_cap_refuses_the_whole_set_rather_than_part_of_it() {
    let mut entries: Vec<(String, KeepWatchView)> = (0..MAX_WATCHED_CLUSTERS - 1)
        .map(|i| (format!("kept-{i}"), watching()))
        .collect();
    entries.push(("a".to_owned(), off(BackgroundSignIn::NotNeeded)));
    entries.push(("b".to_owned(), off(BackgroundSignIn::NotNeeded)));
    let all: BTreeMap<ClusterId, KeepWatchView> = entries.into_iter().collect();
    assert_eq!(kept_count(&all), MAX_WATCHED_CLUSTERS - 1);
    let refused = plan(&["a", "b"], &all).unwrap_err();
    assert!(
        refused.contains(&MAX_WATCHED_CLUSTERS.to_string()),
        "{refused}"
    );
    // One more fits.
    assert_eq!(plan(&["a"], &all).unwrap().turn_on.len(), 1);
}

#[test]
fn the_session_choice_counts_toward_the_cap_over_the_saved_one() {
    let paused = KeepWatchView {
        session: Some(false),
        saved: true,
        ..watching()
    };
    let on = KeepWatchView {
        session: Some(true),
        ..off(BackgroundSignIn::NotNeeded)
    };
    assert_eq!(kept_count(&views(&[("p", paused), ("o", on)])), 1);
}

#[test]
fn the_summary_names_what_was_turned_on_and_what_was_skipped() {
    let plan = WatchPlan {
        turn_on: vec![("a".to_owned(), 1)],
        already: vec![],
        skipped: vec![("b".to_owned(), NEEDS_OWN_CONSENT.to_owned())],
    };
    let text = summary(&plan, |id| format!("<{id}>"));
    assert_eq!(
        text,
        format!("Keep Watching turned on for <a>. <b> skipped: {NEEDS_OWN_CONSENT}.")
    );
    let two = WatchPlan {
        turn_on: vec![("a".to_owned(), 1), ("b".to_owned(), 2)],
        ..WatchPlan::default()
    };
    assert_eq!(
        summary(&two, str::to_owned),
        "Keep Watching turned on for 2 members."
    );
}

#[test]
fn watch_set_is_offered_until_every_member_is_watched() {
    let done = WatchPlan {
        already: vec!["a".to_owned()],
        ..WatchPlan::default()
    };
    assert!(!offered(&Ok(done)));
    let skipped = WatchPlan {
        skipped: vec![("a".to_owned(), "why".to_owned())],
        ..WatchPlan::default()
    };
    assert!(offered(&Ok(skipped)));
    assert!(offered(&Err("cap".to_owned())));
}

#[test]
fn a_members_state_names_its_watch_sign_in_and_alerts() {
    assert_eq!(member_state(None, false), "not watched · alerts off");
    assert_eq!(
        member_state(Some(&watching()), true),
        "watching · alerts on"
    );
    let signed = KeepWatchView {
        sign_in: BackgroundSignIn::On,
        ..watching()
    };
    assert_eq!(
        member_state(Some(&signed), true),
        "watching · background sign-in on · alerts on"
    );
    let confirm = KeepWatchView {
        status: KeepWatching::NeedsConfirming,
        sign_in: BackgroundSignIn::Off,
        ..watching()
    };
    assert_eq!(
        member_state(Some(&confirm), true),
        "sign-in needed · alerts on"
    );
}
