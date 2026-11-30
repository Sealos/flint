//! The words of the keep-watching controls (ADR-0012): the sidebar's badge, the menu entry, and
//! the toggle that lets a cluster's sign-in command run in the background.

use flint_core::keep_watching::{BackgroundSignIn, KeepWatching};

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

/// The sidebar's word for `status`. Health badges are not part of it.
pub(super) fn badge(status: KeepWatching) -> Option<&'static str> {
    match status {
        KeepWatching::Watching => Some("watching"),
        KeepWatching::SignInNeeded | KeepWatching::NeedsConfirming => Some("sign-in needed"),
        KeepWatching::Off | KeepWatching::Paused => None,
    }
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
            "Nothing runs until you allow its sign-in, which a change or a restart turns off."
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
            "Runs without a terminal or input until you quit Flint. Some sign-in commands open a \
             browser when their session has ended; Flint stops waiting after 20 seconds and shows \
             \"sign-in needed\". A change to this context turns it off."
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let elsewhere = [
            include_str!("registry.rs"),
            include_str!("palette.rs"),
            include_str!("workspace_actions.rs"),
            include_str!("workspace_keys.rs"),
            include_str!("row_menu.rs"),
            #[cfg(feature = "automation")]
            include_str!("automation/commands.rs"),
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
            // Settings' Cluster overrides: its background sign-in switch alone.
            "consent_to_settings_sign_in",
            "on_consent",
            "offer_settings_sign_in",
            "HeldSignIn",
        ] {
            for source in elsewhere {
                let code = source.split("#[cfg(test)]").next().unwrap_or(source);
                assert!(!code.contains(grant), "{grant} is reachable");
            }
        }
        // The one sign-in action withdraws a waiting Sign in and never lets a command run.
        let withdraws = "workspace::CancelSignIn";
        for spec in super::super::registry::actions() {
            assert!(
                spec.name == withdraws || !spec.name.contains("SignIn"),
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
        let code = |source: &'static str| source.split("#[cfg(test)]").next().unwrap_or(source);
        let column = code(include_str!("settings_keep_watching.rs"));
        assert_eq!(column.matches("on_consent(&").count(), 1, "only the switch");
        let page = code(include_str!("workspace_settings.rs"));
        assert_eq!(page.matches(".consent_to_settings_sign_in(").count(), 1);
        assert_eq!(page.matches(".offer_settings_sign_in(").count(), 0);
        let thresholds = code(include_str!("workspace_thresholds.rs"));
        assert_eq!(
            thresholds.matches(".consent_to_settings_sign_in(").count(),
            0
        );
        assert_eq!(thresholds.matches(".offer_settings_sign_in(").count(), 1);
        assert_eq!(thresholds.matches(".approve()").count(), 1);
        assert_eq!(thresholds.matches(".turn_background_sign_in(").count(), 0);
    }
}
