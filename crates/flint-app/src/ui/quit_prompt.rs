//! "Press ⌘Q again to quit": the quit shortcut's first press says so in the window it was pressed
//! in, and a second one within [`SHOWN_FOR`] quits. What quitting does and asks is in
//! [`super::closing`]; this is the key press and the message.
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

/// X11 reports a held key as releases each followed at once by a press, not as held. A press
/// this soon after a release is one of those: nobody lets go and presses again as fast.
const REPEAT_GAP: Duration = Duration::from_millis(30);

/// Over everything else deferred (menus, popovers).
const PRIORITY: usize = 1000;

#[derive(Default)]
struct QuitKey {
    press: Press,
    shown: Option<Shown>,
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
    keys: SharedString,
    /// When the shortcut was last let go, where the platform reports it.
    released: Option<Instant>,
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
        let window = window.window_handle();
        cx.defer(move |cx| closing::quit_key_pressed(window, keys, cx));
    })
    .capture_key_up(|event, _, cx| {
        if cx.global::<QuitKey>().shown.is_some() && bound_keys(&event.keystroke, cx).is_some() {
            let now = cx.background_executor().now();
            if let Some(shown) = &mut cx.global_mut::<QuitKey>().shown {
                shown.released = Some(now);
            }
        }
    })
}

/// Whether a press now, with the message showing, is a held key repeating ([`REPEAT_GAP`]).
fn repeats(cx: &App) -> bool {
    let released = cx
        .global::<QuitKey>()
        .shown
        .as_ref()
        .and_then(|shown| shown.released);
    released.is_some_and(|at| cx.background_executor().now().duration_since(at) < REPEAT_GAP)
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

/// Shows the message in `window` for [`SHOWN_FOR`], instead of any other.
pub(super) fn show(window: AnyWindowHandle, keys: SharedString, cx: &mut App) {
    let timeout = cx.spawn(async move |cx| {
        cx.background_executor().timer(SHOWN_FOR).await;
        cx.update(|cx| cx.global_mut::<QuitKey>().shown = None);
    });
    cx.global_mut::<QuitKey>().shown = Some(Shown {
        window,
        keys,
        released: None,
        _timeout: timeout,
    });
}

/// Takes the message away if `window` shows it. Whether it did.
pub(super) fn take_shown(window: AnyWindowHandle, cx: &mut App) -> bool {
    cx.global_mut::<QuitKey>()
        .shown
        .take_if(|shown| shown.window == window)
        .is_some()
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
    let text = SharedString::from(format!("Press {} again to quit", shown.keys));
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
