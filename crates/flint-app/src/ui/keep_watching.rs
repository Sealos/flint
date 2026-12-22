//! The words of the keep-watching controls (ADR-0012): the sidebar's badge, the menu entry, and
//! the toggle that lets a cluster's sign-in command run in the background.

use flint_core::keep_watching::{BackgroundSignIn, KeepWatchView, KeepWatching};

/// What the background sign-in toggle says it does.
pub(super) const SIGN_IN_LABEL: &str =
    "Let Flint run this cluster's sign-in command in the background";

/// Why a build with the automation channel can't turn the toggle on, if this is one. Any local
/// process can press keys through that channel, so a key on the focused toggle proves no person.
pub(super) const SIGN_IN_BLOCKED: Option<&str> = if cfg!(feature = "automation") {
    Some("Background sign-in can't be turned on in a build with the automation channel.")
} else {
    None
};

/// The words for a cluster that needs a sign-in: the card badge, and the coverage line on Home.
pub(super) const SIGN_IN_NEEDED: &str = "sign-in needed";

/// The sidebar's word for `status`. Health badges are not part of it.
pub(super) fn badge(status: KeepWatching) -> Option<&'static str> {
    match status {
        KeepWatching::Watching => Some("watching"),
        KeepWatching::SignInNeeded | KeepWatching::NeedsConfirming => Some(SIGN_IN_NEEDED),
        KeepWatching::Off | KeepWatching::Paused => None,
    }
}

/// What a state set for the running session only adds to the words that show it (#962).
pub(super) const SESSION_SUFFIX: &str = " · this session";

/// `words`, marked as the session's choice when `session` is set.
pub(super) fn for_session(words: &str, session: Option<bool>) -> String {
    match session {
        Some(_) => format!("{words}{SESSION_SUFFIX}"),
        None => words.to_owned(),
    }
}

/// The sidebar's badge for `view`: [`badge`], marked when the state is the session's choice. A
/// cluster turned off for the session reads "off". An unreadable kubeconfig reads "paused".
pub(super) fn session_badge(view: &KeepWatchView) -> Option<String> {
    match (view.session, badge(view.status)) {
        (Some(false), _) => Some(for_session("off", view.session)),
        (Some(true), None) if view.status == KeepWatching::Paused => {
            Some(for_session("paused", view.session))
        }
        (_, Some(word)) => Some(for_session(word, view.session)),
        (_, None) => None,
    }
}

/// What the tooltip adds while a choice for the session is set: what a restart goes back to.
pub(super) fn session_tip(view: &KeepWatchView) -> Option<&'static str> {
    view.session?;
    Some(if view.saved {
        "Set for this session only. After a restart, Flint keeps watching it, as saved."
    } else {
        "Set for this session only. After a restart, Flint stops watching it, as saved."
    })
}

/// Whether the keep-watching button saves watching on, rather than off. It always saves. While a
/// choice for the session is set, that choice decides what runs, so the button turns the saved
/// choice over instead of following what it shows.
pub(super) fn saves_on(view: &KeepWatchView) -> bool {
    match view.session {
        Some(_) => !view.saved,
        None => turns_on(view.status, view.sign_in),
    }
}

/// What a click on the background sign-in toggle approves (#962): the session's choice while
/// keep watching is on for the session alone, which writes nothing; else the saved choice.
pub(super) fn approval_origin(
    view: Option<&KeepWatchView>,
) -> flint_core::keep_watching::ApprovalOrigin {
    use flint_core::keep_watching::ApprovalOrigin;
    match view {
        Some(view) if view.session == Some(true) && !view.saved => ApprovalOrigin::Session,
        _ => ApprovalOrigin::Saved,
    }
}

/// Whether the click [`button_label`] names saves watching on. An unread view reads "Keep
/// Watching".
pub(super) fn click_saves_on(view: Option<&KeepWatchView>) -> bool {
    view.is_none_or(saves_on)
}

/// The keep-watching button's label for `view`: the action its click performs. While a choice
/// for the session is set, that is saving watching on or off ([`saves_on`]), whatever the session
/// shows now, which [`session_state`] says apart. "Stop Watching" never saves watching on.
pub(super) fn button_label(view: Option<&KeepWatchView>) -> &'static str {
    match view {
        Some(view) if view.session.is_some() => {
            if saves_on(view) {
                "Keep Watching"
            } else {
                "Stop Watching"
            }
        }
        Some(view) => toggle_label(view.status, view.sign_in),
        None => toggle_label(KeepWatching::Off, BackgroundSignIn::NotNeeded),
    }
}

/// What the session's choice makes of `view` now, shown beside the button, if one is set:
/// "watching · this session" or "off · this session".
pub(super) fn session_state(view: Option<&KeepWatchView>) -> Option<String> {
    let view = view?;
    view.session?;
    session_badge(view).or_else(|| Some(for_session("not watched", view.session)))
}

/// The keep-watching tooltip for `view`: [`toggle_tip`], or while a choice for the session is
/// set, the state and what a restart goes back to. `click` adds what the button's click does.
pub(super) fn view_tip(view: Option<&KeepWatchView>, click: bool) -> String {
    let (status, may_need_browser) = view.map_or((KeepWatching::Off, false), |v| {
        (v.status, v.may_need_browser)
    });
    let Some(session) = view.and_then(session_tip) else {
        return toggle_tip(status, may_need_browser).to_owned();
    };
    let state = match status {
        KeepWatching::Watching => "Watching in the background.",
        KeepWatching::Off => "Not watching in the background.",
        KeepWatching::SignInNeeded => "Its sign-in failed, so nothing runs.",
        KeepWatching::NeedsConfirming => toggle_tip(status, may_need_browser),
        KeepWatching::Paused => "Paused: a kubeconfig file defining this cluster can't be read.",
    };
    match view.and_then(session_click_tip).filter(|_| click) {
        Some(click) => format!("{state} {session} {click}"),
        None => format!("{state} {session}"),
    }
}

/// What a click on the keep-watching button does while a choice for the session is set.
pub(super) fn session_click_tip(view: &KeepWatchView) -> Option<&'static str> {
    view.session?;
    Some(if saves_on(view) {
        "Click to save it on."
    } else {
        "Click to save it off."
    })
}

/// One entry of the menu beside the keep-watching control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SessionItem {
    /// Turn watching on until the app quits, without saving.
    KeepForSession,
    /// Turn watching off until the app quits, without saving.
    StopForSession,
    /// Drop the session's choice: the saved one applies again.
    UseSaved,
}

impl SessionItem {
    pub(super) fn label(self) -> &'static str {
        match self {
            SessionItem::KeepForSession => "Keep Watching Just This Session",
            SessionItem::StopForSession => "Stop Watching Just This Session",
            SessionItem::UseSaved => "Use Saved Setting",
        }
    }
}

/// The menu beside the keep-watching control: the session's turn on or off, the opposite of
/// what the control shows now, and Use Saved Setting while a choice for the session is set.
pub(super) fn session_items(view: Option<&KeepWatchView>) -> Vec<SessionItem> {
    let Some(view) = view else {
        return vec![SessionItem::KeepForSession];
    };
    let first = if turns_on(view.status, view.sign_in) {
        SessionItem::KeepForSession
    } else {
        SessionItem::StopForSession
    };
    let mut items = vec![first];
    if view.session.is_some() {
        items.push(SessionItem::UseSaved);
    }
    items
}

/// Why a cluster needs a sign-in when its background sign-in ran out of time
/// ([`flint_core::keep_watching::BACKGROUND_SIGN_IN_DEADLINE`]).
pub(super) const OUT_OF_TIME: &str =
    "Its background sign-in did not finish within 20 seconds, so it may need a browser.";

/// The keep-watching control's label.
pub(super) fn toggle_label(status: KeepWatching, sign_in: BackgroundSignIn) -> &'static str {
    match status {
        KeepWatching::Off => "Keep Watching",
        KeepWatching::NeedsConfirming if turns_on(status, sign_in) => "Confirm Keep Watching…",
        KeepWatching::NeedsConfirming
        | KeepWatching::Watching
        | KeepWatching::SignInNeeded
        | KeepWatching::Paused => "Stop Watching",
    }
}

/// What the control's tooltip says about `status`. `may_need_browser`: its background sign-in
/// ran out of time ([`flint_core::keep_watching::KeepWatchView::may_need_browser`]).
pub(super) fn toggle_tip(status: KeepWatching, may_need_browser: bool) -> &'static str {
    match status {
        KeepWatching::Off => "Gather overview data and alerts while this cluster is not selected.",
        KeepWatching::Watching => "Watching in the background. Click to stop.",
        KeepWatching::SignInNeeded if may_need_browser => {
            "Its background sign-in did not finish within 20 seconds, so it may need a browser. \
             Select the cluster to sign in, or click to stop."
        }
        KeepWatching::SignInNeeded => {
            "Its sign-in failed, so nothing runs. Select the cluster to sign in, or click to stop."
        }
        KeepWatching::NeedsConfirming => {
            "Nothing runs until you allow its sign-in, which a change to this context or to its \
             sign-in command turns off."
        }
        KeepWatching::Paused => {
            "Paused: a kubeconfig file defining this cluster can't be read. Click to stop."
        }
    }
}

/// Whether the control turns watching on, rather than off. A cluster waiting for its sign-in
/// toggle is already on: only that toggle can let it run.
pub(super) fn turns_on(status: KeepWatching, sign_in: BackgroundSignIn) -> bool {
    match status {
        KeepWatching::Off => true,
        KeepWatching::NeedsConfirming => {
            !matches!(sign_in, BackgroundSignIn::Off | BackgroundSignIn::On)
        }
        _ => false,
    }
}

/// Whether the sign-in toggle can be used now. Turning it off always can.
pub(super) fn sign_in_enabled(
    status: KeepWatching,
    sign_in: BackgroundSignIn,
    refused: bool,
) -> bool {
    match sign_in {
        BackgroundSignIn::On => true,
        BackgroundSignIn::Off => status != KeepWatching::Off && !refused,
        BackgroundSignIn::NotNeeded | BackgroundSignIn::Unavailable => false,
    }
}

/// What the sign-in toggle's tooltip says.
pub(super) fn sign_in_tip(status: KeepWatching, sign_in: BackgroundSignIn) -> &'static str {
    match sign_in {
        BackgroundSignIn::Unavailable => {
            "Not available: this cluster's sign-in can't be stopped once it runs, or can't be read."
        }
        _ if status == KeepWatching::Off => "Turn on Keep Watching first.",
        _ => {
            "Runs without a terminal or input, and again after a restart while Keep Watching is \
             saved on. Some sign-in commands open a browser when their session has ended; Flint \
             stops waiting after 20 seconds and shows \"sign-in needed\". A change to this \
             context or to its sign-in command turns it off."
        }
    }
}

/// The cluster whose background sign-in click still awaiting its offer `command` drops
/// ([`SignInAsks::off`]): every Off, and Use Saved Setting only when it turns watching off, that
/// is for a cluster on for the session without a saved entry for the route it has now, or one
/// not reported yet. Over a saved on for that route it stays watched, and the answer still
/// counts.
pub(super) fn ends_sign_in_ask<'a>(
    command: &'a flint_core::Command,
    views: &std::collections::BTreeMap<String, KeepWatchView>,
    settings: &flint_core::Settings,
) -> Option<&'a str> {
    use flint_core::Command;
    use flint_core::keep_watching::SessionKeepWatching;
    match command {
        Command::RevokeBackgroundSignIn(cluster)
        | Command::DisconnectCluster(cluster)
        | Command::SetKeepWatching {
            cluster,
            definition: None,
        }
        | Command::SetSessionKeepWatching {
            cluster,
            choice: SessionKeepWatching::Off { .. },
        } => Some(cluster),
        Command::SetSessionKeepWatching {
            cluster,
            choice: SessionKeepWatching::UseSaved,
        } => views
            .get(cluster)
            .is_none_or(|view| {
                let saved = settings
                    .watched_cluster(cluster)
                    .map(|entry| entry.server.as_str());
                view.session == Some(true)
                    && (saved.is_none() || saved != view.grant_route.as_deref())
            })
            .then_some(cluster.as_str()),
        _ => None,
    }
}

/// The newest click on each cluster's background sign-in toggle whose offer is still awaited: an
/// offer that answers an older click, or one made before the toggle, keep watching for the
/// session or the cluster was turned off, is dropped, so a late answer never turns a sign-in
/// command on after an Off.
#[derive(Debug, Default)]
pub(super) struct SignInAsks {
    asked: std::collections::HashMap<String, u64>,
    /// The number of the next click; never reused.
    next: u64,
}

impl SignInAsks {
    /// A click on `cluster`'s toggle: the number its answer must carry. It replaces any before.
    pub fn ask(&mut self, cluster: &str) -> u64 {
        self.next += 1;
        self.asked.insert(cluster.to_owned(), self.next);
        self.next
    }

    /// Whether the answer to click `ask` still counts: it is the newest for `cluster`, and
    /// nothing turned it off since. It counts once.
    pub fn answered(&mut self, cluster: &str, ask: u64) -> bool {
        if self.asked.get(cluster) != Some(&ask) {
            return false;
        }
        self.asked.remove(cluster);
        true
    }

    /// An Off for `cluster`: an answer still awaited no longer counts.
    pub fn off(&mut self, cluster: &str) {
        self.asked.remove(cluster);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(status: KeepWatching, session: Option<bool>, saved: bool) -> KeepWatchView {
        KeepWatchView {
            status,
            may_need_browser: false,
            waiting_turn: false,
            feed_up: false,
            connect_failure: None,
            retry_at: None,
            sign_in: BackgroundSignIn::NotNeeded,
            command: None,
            shown_sign_in: None,
            definition: Some(7),
            refusal: None,
            session,
            saved,
            route: None,
            grant_route: None,
            credential: None,
        }
    }

    // covers UP-139: the caret offers the session's opposite of what the control does now, and
    // Use Saved Setting only while a choice for the session is set.
    #[test]
    fn the_caret_menu_turns_the_session_on_or_off_and_uses_the_saved_setting() {
        let off = view(KeepWatching::Off, None, false);
        assert_eq!(session_items(Some(&off)), [SessionItem::KeepForSession]);
        let on = view(KeepWatching::Watching, None, true);
        assert_eq!(session_items(Some(&on)), [SessionItem::StopForSession]);
        let session_on = view(KeepWatching::Watching, Some(true), false);
        assert_eq!(
            session_items(Some(&session_on)),
            [SessionItem::StopForSession, SessionItem::UseSaved]
        );
        let session_off = view(KeepWatching::Off, Some(false), true);
        assert_eq!(
            session_items(Some(&session_off)),
            [SessionItem::KeepForSession, SessionItem::UseSaved]
        );
        assert_eq!(
            SessionItem::KeepForSession.label(),
            "Keep Watching Just This Session"
        );
        assert_eq!(SessionItem::UseSaved.label(), "Use Saved Setting");
    }

    // covers UP-139: the badge says when its state is the session's alone, and the tooltip says
    // what a restart goes back to.
    #[test]
    fn a_session_state_is_marked_this_session() {
        let on = view(KeepWatching::Watching, Some(true), false);
        assert_eq!(
            session_badge(&on).as_deref(),
            Some("watching · this session")
        );
        let off = view(KeepWatching::Off, Some(false), true);
        assert_eq!(session_badge(&off).as_deref(), Some("off · this session"));
        let saved = view(KeepWatching::Watching, None, true);
        assert_eq!(session_badge(&saved).as_deref(), Some("watching"));
        assert_eq!(session_badge(&view(KeepWatching::Off, None, false)), None);
        assert!(session_tip(&on).unwrap().contains("stops watching"));
        assert!(session_tip(&off).unwrap().contains("keeps watching"));
        assert_eq!(session_tip(&saved), None);
        assert_eq!(
            for_session("Stop Watching", Some(true)),
            "Stop Watching · this session"
        );
        assert_eq!(for_session("Stop Watching", None), "Stop Watching");
    }

    // covers UP-139: the button always saves; while the session decides, it turns the saved
    // choice over.
    #[test]
    fn the_button_saves_the_other_saved_choice_while_the_session_decides() {
        assert!(saves_on(&view(KeepWatching::Off, None, false)));
        assert!(!saves_on(&view(KeepWatching::Watching, None, true)));
        let on_unsaved = view(KeepWatching::Watching, Some(true), false);
        assert!(saves_on(&on_unsaved));
        assert_eq!(session_click_tip(&on_unsaved), Some("Click to save it on."));
        let off_saved = view(KeepWatching::Off, Some(false), true);
        assert!(!saves_on(&off_saved));
        assert_eq!(session_click_tip(&off_saved), Some("Click to save it off."));
        assert_eq!(
            session_click_tip(&view(KeepWatching::Off, None, false)),
            None
        );
        let tip = view_tip(Some(&on_unsaved), true);
        assert!(!tip.contains("Click to stop"), "{tip}");
        assert!(tip.ends_with("Click to save it on."), "{tip}");
        assert!(!view_tip(Some(&on_unsaved), false).contains("Click"));
        assert_eq!(
            view_tip(Some(&view(KeepWatching::Watching, None, true)), true),
            toggle_tip(KeepWatching::Watching, false)
        );
    }

    // covers UP-139: on for the session while a kubeconfig file defining it can't be read, the
    // sidebar badge and the overview say "paused · this session", and the tooltip says why and
    // what a restart goes back to.
    #[test]
    fn a_session_watch_paused_by_an_unreadable_file_reads_paused_this_session() {
        let paused = view(KeepWatching::Paused, Some(true), false);
        assert_eq!(
            session_badge(&paused).as_deref(),
            Some("paused · this session")
        );
        assert_eq!(
            session_state(Some(&paused)).as_deref(),
            Some("paused · this session")
        );
        let tip = view_tip(Some(&paused), false);
        assert!(tip.starts_with("Paused: a kubeconfig file"), "{tip}");
        assert!(
            tip.contains("After a restart, Flint stops watching it"),
            "{tip}"
        );
        // Without a choice for the session the sidebar stays as before.
        assert_eq!(session_badge(&view(KeepWatching::Paused, None, true)), None);
    }

    #[test]
    fn a_paused_cluster_is_called_paused_in_its_tooltip() {
        assert!(toggle_tip(KeepWatching::Paused, false).starts_with("Paused:"));
    }

    #[test]
    fn the_background_sign_in_texts_name_its_deadline() {
        let deadline = flint_core::keep_watching::BACKGROUND_SIGN_IN_DEADLINE.as_secs();
        let named = format!("{deadline} seconds");
        let consent = sign_in_tip(KeepWatching::Watching, BackgroundSignIn::Off);
        assert!(consent.contains(&named), "{consent}");
        assert!(consent.contains("open a browser"), "{consent}");
        assert!(consent.contains("after a restart"), "{consent}");
        assert!(OUT_OF_TIME.contains(&named));
        let tip = toggle_tip(KeepWatching::SignInNeeded, true);
        assert!(tip.contains(&named) && tip.contains("browser"), "{tip}");
        assert!(!toggle_tip(KeepWatching::SignInNeeded, false).contains("browser"));
    }

    #[test]
    fn the_sidebar_only_says_watching_or_sign_in_needed() {
        assert_eq!(badge(KeepWatching::Watching), Some("watching"));
        assert_eq!(badge(KeepWatching::SignInNeeded), Some("sign-in needed"));
        assert_eq!(badge(KeepWatching::NeedsConfirming), Some("sign-in needed"));
        assert_eq!(badge(KeepWatching::Off), None);
        assert_eq!(badge(KeepWatching::Paused), None);
    }

    #[test]
    fn a_cluster_waiting_for_its_sign_in_toggle_can_be_stopped() {
        let waiting = KeepWatching::NeedsConfirming;
        assert!(!turns_on(waiting, BackgroundSignIn::Off));
        assert_eq!(
            toggle_label(waiting, BackgroundSignIn::Off),
            "Stop Watching"
        );
        assert!(turns_on(waiting, BackgroundSignIn::NotNeeded));
        assert_eq!(
            toggle_label(waiting, BackgroundSignIn::NotNeeded),
            "Confirm Keep Watching…"
        );
        assert!(!turns_on(KeepWatching::SignInNeeded, BackgroundSignIn::On));
    }

    #[test]
    fn the_sign_in_toggle_is_disabled_when_it_cannot_be_turned_on() {
        let waiting = KeepWatching::NeedsConfirming;
        assert!(sign_in_enabled(waiting, BackgroundSignIn::Off, false));
        assert!(!sign_in_enabled(waiting, BackgroundSignIn::Off, true));
        assert!(!sign_in_enabled(
            KeepWatching::Off,
            BackgroundSignIn::Off,
            false
        ));
        assert!(!sign_in_enabled(
            waiting,
            BackgroundSignIn::Unavailable,
            false
        ));
        assert!(sign_in_enabled(
            KeepWatching::Paused,
            BackgroundSignIn::On,
            true
        ));
    }

    // Consent comes from the toggle alone: no registered action, and so no palette command, key
    // binding or automation `dispatch`, reaches what grants it.
    #[test]
    fn no_action_palette_or_automation_path_can_grant_the_sign_in() {
        // A test-only helper can precede production handlers. Scan each file in full.
        let elsewhere = [
            include_str!("registry.rs"),
            include_str!("palette.rs"),
            include_str!("workspace_actions.rs"),
            include_str!("workspace_keys.rs"),
            include_str!("row_menu.rs"),
            #[cfg(feature = "automation")]
            include_str!("automation/commands.rs"),
            #[cfg(feature = "automation")]
            include_str!("automation/keys.rs"),
            #[cfg(feature = "automation")]
            include_str!("automation/predicate.rs"),
            #[cfg(feature = "automation")]
            include_str!("automation/setup.rs"),
            #[cfg(feature = "automation")]
            include_str!("automation/protocol.rs"),
            #[cfg(feature = "automation")]
            include_str!("automation/mod.rs"),
        ];
        for grant in [
            "turn_background_sign_in",
            "offer_keep_watching",
            "ApproveKeepWatching",
            ".approve()",
            // A set member's one sign-in: its Sign in click alone.
            "sign_in_set_member",
            "sign_in_member",
            "MemberSignIn",
            // A watched cluster's one sign-in: its home card's Sign in click alone.
            "sign_in_home_card",
            "sign_in_watched",
            "CardSignIn",
            // Several watched clusters' sign-ins: Home's group and queue buttons alone (#1306).
            "start_sign_ins",
            "allow_sign_ins",
            "sign_in_home_clusters",
            "SignInsClick",
            // A fleet action's clusters: the buttons of its connect step alone (#1176).
            "sign_in_fleet_clusters",
            "fleet_connect",
            // Settings' Cluster overrides: its background sign-in switch alone.
            "consent_to_settings_sign_in",
            "on_consent",
            "offer_settings_sign_in",
            "HeldSignIn",
        ] {
            for source in elsewhere {
                assert!(!source.contains(grant), "{grant} is reachable");
            }
        }
        // The sign-in actions withdraw waiting Sign ins and never let a command run.
        let withdraws = ["workspace::CancelSignIn", "workspace::StopHomeSignIns"];
        for spec in super::super::registry::actions() {
            assert!(
                withdraws.contains(&spec.name) || !spec.name.contains("SignIn"),
                "{}",
                spec.name
            );
        }
        let callers = include_str!("workspace.rs")
            .matches(".turn_background_sign_in(")
            .count();
        assert_eq!(callers, 1, "only the toggle's handler");
        // Settings: the row's switch asks the core for an offer and approves it; a Save carries
        // it, and the core gives the consent with the write.
        let column = include_str!("settings_keep_watching.rs");
        assert_eq!(column.matches("on_consent(&").count(), 1, "only the switch");
        let page = include_str!("workspace_settings.rs");
        assert_eq!(page.matches(".consent_to_settings_sign_in(").count(), 1);
        assert_eq!(page.matches(".offer_settings_sign_in(").count(), 0);
        let thresholds = include_str!("workspace_thresholds.rs");
        assert_eq!(
            thresholds.matches(".consent_to_settings_sign_in(").count(),
            0
        );
        assert_eq!(thresholds.matches(".offer_settings_sign_in(").count(), 1);
        assert_eq!(thresholds.matches(".approve()").count(), 1);
        assert_eq!(thresholds.matches(".turn_background_sign_in(").count(), 0);
    }

    // covers UP-139: the button names what its click does. While the session decides, that is
    // saving on or off, never "Stop Watching" for a click that saves watching on; the session's
    // state shows apart.
    #[test]
    fn the_button_names_its_action_and_the_session_state_shows_apart() {
        let on_for_session = view(KeepWatching::Watching, Some(true), false);
        assert!(saves_on(&on_for_session));
        assert_eq!(button_label(Some(&on_for_session)), "Keep Watching");
        assert_eq!(
            session_state(Some(&on_for_session)).as_deref(),
            Some("watching · this session")
        );
        let off = view(KeepWatching::Off, Some(false), true);
        assert!(!saves_on(&off));
        assert_eq!(button_label(Some(&off)), "Stop Watching");
        assert_eq!(
            session_state(Some(&off)).as_deref(),
            Some("off · this session")
        );
        let both = view(KeepWatching::Watching, Some(true), true);
        assert_eq!(button_label(Some(&both)), "Stop Watching");
        for session in [Some(true), Some(false)] {
            for saved in [true, false] {
                for status in [
                    KeepWatching::Watching,
                    KeepWatching::Off,
                    KeepWatching::Paused,
                ] {
                    let v = view(status, session, saved);
                    assert_eq!(
                        click_saves_on(Some(&v)),
                        button_label(Some(&v)) != "Stop Watching",
                        "{v:?}"
                    );
                    if button_label(Some(&v)) == "Stop Watching" {
                        assert!(!saves_on(&v), "{v:?}");
                    }
                }
            }
        }
        let plain = view(KeepWatching::Watching, None, true);
        assert_eq!(button_label(Some(&plain)), "Stop Watching");
        assert_eq!(session_state(Some(&plain)), None);
    }

    // Use Saved Setting drops a background sign-in click awaiting its offer only when it turns
    // watching off: over a saved on, the cluster stays watched and the answer still counts.
    #[test]
    fn use_saved_drops_a_sign_in_click_only_when_watching_turns_off() {
        use flint_core::Command;
        use flint_core::keep_watching::SessionKeepWatching;
        let use_saved = |cluster: &str| Command::SetSessionKeepWatching {
            cluster: cluster.to_owned(),
            choice: SessionKeepWatching::UseSaved,
        };
        let route = |view: KeepWatchView| KeepWatchView {
            grant_route: Some("https://now.example".to_owned()),
            credential: None,
            ..view
        };
        let views = std::collections::BTreeMap::from([
            (
                "alone".to_owned(),
                route(view(KeepWatching::Watching, Some(true), false)),
            ),
            (
                "saved".to_owned(),
                route(view(KeepWatching::Watching, Some(true), true)),
            ),
            (
                "elsewhere".to_owned(),
                route(view(KeepWatching::Watching, Some(true), true)),
            ),
            (
                "off".to_owned(),
                route(view(KeepWatching::Off, Some(false), true)),
            ),
        ]);
        let entry = |context: &str, server: &str| {
            flint_core::keep_watching::WatchedCluster::new(context, server)
        };
        let settings = flint_core::Settings {
            watched_clusters: vec![
                entry("saved", "https://now.example"),
                entry("elsewhere", "https://before.example"),
                entry("off", "https://now.example"),
            ],
            ..Default::default()
        };
        let ends =
            |command: &Command| ends_sign_in_ask(command, &views, &settings).map(str::to_owned);
        assert_eq!(ends(&use_saved("alone")).as_deref(), Some("alone"));
        assert_eq!(ends(&use_saved("unknown")).as_deref(), Some("unknown"));
        assert_eq!(
            ends(&use_saved("elsewhere")).as_deref(),
            Some("elsewhere"),
            "saved for another route, it turns off"
        );
        assert_eq!(ends(&use_saved("saved")), None);
        assert_eq!(ends(&use_saved("off")), None);
        let off = Command::SetSessionKeepWatching {
            cluster: "saved".to_owned(),
            choice: SessionKeepWatching::Off { route: None },
        };
        assert_eq!(ends(&off).as_deref(), Some("saved"));
        let saved_off = Command::SetKeepWatching {
            cluster: "saved".to_owned(),
            definition: None,
        };
        assert_eq!(ends(&saved_off).as_deref(), Some("saved"));

        let mut asks = SignInAsks::default();
        let ask = asks.ask("saved");
        if let Some(cluster) = ends(&use_saved("saved")) {
            asks.off(&cluster);
        }
        assert!(asks.answered("saved", ask), "it stays watched");
    }

    // covers UP-139: a late answer to the background sign-in toggle counts only for the newest
    // click, once, and not after an Off (the toggle, keep watching or the session's choice).
    #[test]
    fn only_the_newest_sign_in_click_is_answered() {
        let mut asks = SignInAsks::default();
        let older = asks.ask("a");
        let newer = asks.ask("a");
        assert!(!asks.answered("a", older), "a newer click replaces it");
        assert!(asks.answered("a", newer));
        assert!(!asks.answered("a", newer), "it counts once");

        let before_off = asks.ask("b");
        asks.off("b");
        assert!(!asks.answered("b", before_off), "turned off since");
        let again = asks.ask("b");
        assert_ne!(again, before_off, "numbers are never reused");
        assert!(asks.answered("b", again));
    }
}
