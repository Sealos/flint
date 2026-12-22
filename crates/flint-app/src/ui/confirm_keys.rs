//! Whether the key being handled may confirm a dialog (#1404). A review opens its confirmation by
//! itself, so a key can reach it that was meant for what had focus before: one still held down,
//! or the next one typed. Such a key confirms nothing: a key counts for a dialog only if it was
//! pressed [`SETTLE`] or more after that dialog was drawn. Its repeats and its release count as
//! the press they belong to.
//!
//! Presses are noted before anything handles them, and releases on their way to whatever has
//! focus ([`released`]). A release that is missed (macOS sends none for a key let go under Cmd)
//! leaves the key held here, so its next press confirms nothing and the one after does.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use gpui_kit::*;

/// How long after it was drawn a dialog takes no confirming key.
pub(super) const SETTLE: Duration = Duration::from_millis(500);

/// One key: when it was pressed, and whether it was let go since.
struct Press {
    at: Instant,
    up: bool,
}

#[derive(Default)]
struct Keys {
    presses: HashMap<String, Press>,
    /// The key whose press or release is being handled.
    handling: Option<String>,
}

impl Global for Keys {}

/// Notes every key press from here on. Call once at startup.
pub(super) fn init(cx: &mut App) {
    cx.intercept_keystrokes(|event, _, cx| {
        let key = event.keystroke.key.clone();
        let at = cx.background_executor().now();
        let keys = cx.default_global::<Keys>();
        // Still down: this is a repeat of the same press.
        if keys.presses.get(&key).is_none_or(|press| press.up) {
            keys.presses.insert(key.clone(), Press { at, up: false });
        }
        handle(key, cx);
    })
    .detach();
}

/// Notes that `key` was let go. A button acts on the release, after this.
pub(in crate::ui) fn released(key: &str, cx: &mut App) {
    if let Some(press) = cx.default_global::<Keys>().presses.get_mut(key) {
        press.up = true;
        handle(key.to_owned(), cx);
    }
}

/// `key` is being handled until this event is over.
fn handle(key: String, cx: &mut App) {
    cx.default_global::<Keys>().handling = Some(key);
    cx.defer(|cx| cx.default_global::<Keys>().handling = None);
}

/// Whether what is being handled now is a key that may not answer a dialog drawn at `drawn`
/// (`None`: not drawn yet). A click, or an action no key asked for, always may.
pub(super) fn too_early(drawn: Option<Instant>, cx: &App) -> bool {
    let Some(keys) = cx.try_global::<Keys>() else {
        return false;
    };
    keys.handling
        .as_ref()
        .and_then(|key| keys.presses.get(key))
        .is_some_and(|press| drawn.is_none_or(|drawn| press.at < drawn + SETTLE))
}

#[cfg(test)]
#[path = "confirm_keys_tests.rs"]
mod tests;
