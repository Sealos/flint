//! "Press ⌘Q again to quit": the quit shortcut's first press says so in the window it was pressed
//! in, and a second one within [`SHOWN_FOR`] quits. What quitting does and asks is in
//! [`super::closing`]; when it only stops kept watches, the message says so. This is the key press and the message.
//!
//! Only the shortcut gets this. On macOS the key reaches the window before the menu bar, so GPUI
//! dispatches it as a keystroke, and a click on the menu's Quit as a bare action. A keystroke
//! bound to Quit is noted before its action runs, which tells the two apart. The action then lets
//! the key through to [`listen`], around the whole window, because only the key event itself says
//! whether the key is being held down.

// module-tests: closing_tests.rs

use std::time::{Duration, Instant};

use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::*;

use super::closing;
use super::registry::{Quit, keystroke_hint};

/// How long the message shows, and how long a second press quits.
pub(super) const SHOWN_FOR: Duration = Duration::from_secs(2);

/// X11 repeats a held key as a release followed at once by a press, and GPUI does not mark the
/// press as held. GPUI drops most of those releases; a press this soon after one that got through
/// is a repeat too, since nobody lets go and presses again as fast.
const REPEAT_GAP: Duration = Duration::from_millis(30);

/// Over everything else deferred (menus, popovers).
const PRIORITY: usize = 1000;

#[derive(Default)]
struct QuitKey {
    press: Press,
    shown: Option<Shown>,
    /// When a key was last let go since the press that brought the message. macOS reports no
    /// release while Cmd is down.
    released: Option<Instant>,
}

impl Global for QuitKey {}

/// The keystroke being dispatched, as far as Quit is concerned. Back to `Other` once it ends.
#[derive(Default)]
enum Press {
    #[default]
    Other,
    /// These keys are bound to Quit, which has not run: another binding may take them.
    Bound(SharedString),
    /// These keys ran Quit.
    Quits(SharedString),
}

/// The message on screen.
struct Shown {
    window: AnyWindowHandle,
    text: SharedString,
    /// How many kept watches it says quitting stops.
    watching: usize,
    /// Takes the message away. Dropped, and so stopped, with it.
    _timeout: Task<()>,
}

/// Notes each keystroke bound to Quit before its action runs. Call once at startup.
pub(super) fn install(cx: &mut App) {
    cx.set_global(QuitKey::default());
    cx.intercept_keystrokes(|event, _, cx| {
        if let Some(keys) = bound_keys(&event.keystroke, cx) {
            cx.global_mut::<QuitKey>().press = Press::Bound(keys);
            cx.defer(|cx| cx.global_mut::<QuitKey>().press = Press::Other);
        }
    })
    .detach();
}

/// Whether the Quit being handled came from its key. If so the key goes on to [`listen`], which
/// handles it.
pub(super) fn takes_key(cx: &mut App) -> bool {
    let keys = match &cx.global::<QuitKey>().press {
        Press::Other => return false,
        Press::Bound(keys) | Press::Quits(keys) => keys.clone(),
    };
    cx.global_mut::<QuitKey>().press = Press::Quits(keys);
    cx.propagate();
    true
}

/// Handles the quit shortcut on `el`, the element around a window's whole content.
pub(super) fn listen(el: Div) -> Div {
    el.capture_key_down(|event, window, cx| {
        let Press::Quits(keys) = &cx.global::<QuitKey>().press else {
            return;
        };
        let keys = keys.clone();
        // Handled: otherwise macOS would offer the key to the menu bar, whose Quit quits at once.
        cx.stop_propagation();
        if event.is_held || repeats(cx) {
            return;
        }
        cx.global_mut::<QuitKey>().released = None;
        let window = window.window_handle();
        cx.defer(move |cx| closing::quit_key_pressed(window, keys, cx));
    })
    .capture_key_up(|_, _, cx| {
        // Any key: the modifier may be up already, so the keystroke need not be the shortcut.
        // The message comes once the press has been handled, which may be after this.
        let key = cx.global::<QuitKey>();
        if key.shown.is_some() || matches!(key.press, Press::Quits(_)) {
            let now = cx.background_executor().now();
            cx.global_mut::<QuitKey>().released = Some(now);
        }
    })
}

/// Whether a press now, not marked as held, is still a held key repeating under the message.
fn repeats(cx: &App) -> bool {
    let key = cx.global::<QuitKey>();
    if key.shown.is_none() {
        return false;
    }
    let now = cx.background_executor().now();
    let since_release = key.released.map(|at| now.duration_since(at));
    is_repeat(since_release, cx.platform_info().os)
}

/// [`repeats`], given how long ago a key was let go, if one was since the message came. Linux
/// reports every real release, so a press without one is a repeat; macOS marks its repeats.
pub(super) fn is_repeat(since_release: Option<Duration>, os: OperatingSystem) -> bool {
    since_release.map_or(os == OperatingSystem::Linux, |since| since < REPEAT_GAP)
}

/// `keystroke` as the OS writes it, if it is bound to Quit.
fn bound_keys(keystroke: &Keystroke, cx: &App) -> Option<SharedString> {
    let keymap = cx.key_bindings();
    let keymap = keymap.borrow();
    let binding = keymap.bindings_for_action(&Quit).rfind(|binding| {
        binding.match_keystrokes(std::slice::from_ref(keystroke)) == Some(false)
    })?;
    let key = binding.keystrokes().first()?;
    Some(keystroke_hint(key.modifiers(), key.key(), cx.platform_info().os).into())
}

/// What the message says for `keys` while `watching` clusters are kept watching.
fn text(keys: &str, watching: usize) -> String {
    match watching {
        0 => format!("Press {keys} again to quit"),
        1 => format!("Press {keys} again to quit and stop watching 1 cluster"),
        n => format!("Press {keys} again to quit and stop watching {n} clusters"),
    }
}

/// Shows the message in `window` for [`SHOWN_FOR`], instead of any other.
pub(super) fn show(window: AnyWindowHandle, keys: SharedString, watching: usize, cx: &mut App) {
    let timeout = cx.spawn(async move |cx| {
        cx.background_executor().timer(SHOWN_FOR).await;
        cx.update(|cx| cx.global_mut::<QuitKey>().shown = None);
    });
    cx.global_mut::<QuitKey>().shown = Some(Shown {
        window,
        text: text(&keys, watching).into(),
        watching,
        _timeout: timeout,
    });
}

/// Takes the message away if `window` shows it, and returns how many kept watches it said stop.
pub(super) fn take_shown(window: AnyWindowHandle, cx: &mut App) -> Option<usize> {
    cx.global_mut::<QuitKey>()
        .shown
        .take_if(|shown| shown.window == window)
        .map(|shown| shown.watching)
}

/// Draws the view of `cx` again whenever the message comes or goes.
pub(super) fn observe<V: 'static>(cx: &mut Context<V>) {
    cx.observe_global::<QuitKey>(|_, cx| cx.notify()).detach();
}

/// The message, centred over `window`, while it shows there. Clicks go through it.
pub(super) fn message(window: &Window, cx: &App) -> Option<impl IntoElement + use<>> {
    let shown = cx.global::<QuitKey>().shown.as_ref()?;
    if shown.window != window.window_handle() {
        return None;
    }
    let text = shown.text.clone();
    let theme = cx.theme();
    Some(
        deferred(
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .id("quit-again")
                        .role(Role::Status)
                        .aria_label(text.clone())
                        .px_4()
                        .py_2()
                        .bg(theme.popover)
                        .text_color(theme.popover_foreground)
                        .border_1()
                        .border_color(theme.border)
                        .rounded(theme.radius_lg)
                        .shadow_lg()
                        .child(text)
                        .test_support(),
                ),
        )
        .with_priority(PRIORITY),
    )
}
