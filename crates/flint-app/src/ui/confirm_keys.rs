//! Whether the key being handled may confirm a dialog (#1404). A review opens its confirmation by
//! itself, so a key can reach it that was meant for what had focus before: one still held down,
//! or the next one typed. Such a key confirms nothing: a key counts for a dialog only if it was
//! pressed [`SETTLE`] or more after that dialog was drawn. Its repeats and its release count as
//! the press they belong to.
//!
//! Presses are noted before anything handles them, and releases at the root of each window,
//! whatever has focus in it. Another application's keys are not heard, so once a window becomes
//! active its dialogs count as drawn anew: a key held since before repeats within the wait, as a
//! plain press where the platform marks no repeats (X11), and stays that press. A release that is
//! missed (let go in another application, while nothing in the window has focus, or on macOS under
//! Cmd) leaves the key held here, so its
//! next press confirms nothing and the one after does.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use gpui_kit::*;

use super::confirm;

/// How long after it was drawn a dialog takes no confirming key.
pub(super) const SETTLE: Duration = Duration::from_millis(500);

/// One key: when it was pressed, and whether it was let go since.
struct Press {
    /// `None` for one heard only as a repeat: it was pressed at some time before.
    at: Option<Instant>,
    up: bool,
}

#[derive(Default)]
struct Keys {
    presses: HashMap<String, Press>,
    /// The key whose press or release is being handled.
    handling: Option<String>,
    /// Whether what is being handled began its press.
    began: bool,
}

impl Global for Keys {}

/// Notes every key press and release from here on, in windows opened from here on. Call once at
/// startup.
pub(super) fn init(cx: &mut App) {
    cx.intercept_keystrokes(|event, _, cx| {
        let key = event.keystroke.key.clone();
        let at = Some(cx.background_executor().now());
        let keys = cx.default_global::<Keys>();
        // Still down: this is a repeat of the same press.
        keys.began = keys.presses.get(&key).is_none_or(|press| press.up);
        if keys.began {
            keys.presses.insert(key.clone(), Press { at, up: false });
        }
        handle(key, cx);
    })
    .detach();
    base::Root::register_plugin(cx, WindowKeys::new);
}

/// Hears the keys of one window, around its whole content, and when it becomes active.
struct WindowKeys {
    _activation: Subscription,
}

impl WindowKeys {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let _activation = cx.observe_window_activation(window, |_, window, cx| {
            if window.is_window_active() {
                confirm::draw_all_again(window, cx);
            }
        });
        WindowKeys { _activation }
    }
}

impl Render for WindowKeys {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Empty
    }
}

impl base::RootPlugin for WindowKeys {
    fn decorate(
        &self,
        surface: AnyElement,
        _: &base::Root,
        _: &mut Window,
        _: &mut App,
    ) -> impl IntoElement {
        div()
            .size_full()
            .capture_key_down(|event, _, cx| {
                if event.is_held {
                    repeats(&event.keystroke.key, cx);
                }
            })
            .capture_key_up(|event, _, cx| released(&event.keystroke.key, cx))
            .child(surface)
    }
}

/// The platform says the press of `key` being handled is a repeat: if none was known, it began
/// unheard, and counts for no dialog until it is let go.
fn repeats(key: &str, cx: &mut App) {
    let keys = cx.default_global::<Keys>();
    if keys.began
        && let Some(press) = keys.presses.get_mut(key)
    {
        press.at = None;
    }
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
    cx.defer(|cx| {
        let keys = cx.default_global::<Keys>();
        keys.handling = None;
        keys.began = false;
    });
}

/// The key being handled now, if one is, with its press.
fn handled(cx: &App) -> Option<(&str, &Press)> {
    let keys = cx.try_global::<Keys>()?;
    let key = keys.handling.as_deref()?;
    Some((key, keys.presses.get(key)?))
}

/// Whether `press` began before `time`, or that is not known.
fn before(press: &Press, time: Option<Instant>) -> bool {
    press
        .at
        .zip(time)
        .is_none_or(|(pressed, time)| pressed < time)
}

/// Whether what is being handled now is a key that may not confirm a dialog drawn at `drawn`
/// (`None`: not drawn yet). A click, or an action no key asked for, always may.
pub(super) fn too_early(drawn: Option<Instant>, cx: &App) -> bool {
    handled(cx).is_some_and(|(_, press)| before(press, drawn.map(|drawn| drawn + SETTLE)))
}

/// Whether what is being handled now is a key that was down before a dialog was drawn at `drawn`,
/// which may not cancel it either. Escape always may: it answers nothing.
pub(super) fn held_over(drawn: Option<Instant>, cx: &App) -> bool {
    handled(cx).is_some_and(|(key, press)| key != "escape" && before(press, drawn))
}

#[cfg(test)]
#[path = "confirm_keys_tests.rs"]
mod tests;
