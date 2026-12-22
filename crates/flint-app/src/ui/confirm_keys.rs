//! Whether the key being handled may answer a dialog (#1404). A review opens its confirmation by
//! itself, and a window becomes active with one open, so a key can reach it that was meant for
//! something else: one still held down, or the next one typed. Only a *known* key confirms, and
//! only if it was pressed once the dialog had *settled*.
//!
//! What is known of a key since Flint's window last became active:
//!
//! | Heard of the key so far                  | A press of it is                | Then it is      |
//! |------------------------------------------|---------------------------------|-----------------|
//! | nothing, before [`UNHEARD`] is over      | unknown: it may be a repeat     | down, unknown   |
//! | nothing, after that                      | known                           | down, known     |
//! | it is down, known or unknown             | a repeat: part of that press    | as it was       |
//! | it went up                               | known                           | down, known     |
//! | any of these but down, a modifier held   | unknown: it asks for no answer  | down, unknown   |
//!
//! Its release ends the press and counts as that press does. A release with no press, or of
//! another key than the one pressed last, counts as an unknown press: a focused button acts on the
//! release of Enter and of Space alike, whichever was pressed on it. A press the platform marks as
//! a repeat while the key is not down here is unknown too.
//!
//! No clock can tell a repeat from a press where the platform marks none (X11), and Enter's binding
//! runs before a mark is seen: hence the table. [`UNHEARD`] is longer than the usual delays before a
//! held key repeats, and two more frames end it, as below. A release goes unheard only while nothing
//! in the window has focus, or on macOS under Cmd; the key then stays down here, so its next press
//! confirms nothing and the one after does.
//!
//! A dialog has settled ([`Shown`]) once it has been fully visible, in a window that is in front,
//! for [`SETTLE`] and two more frames came. Each time its window comes to the front it settles anew:
//! nobody read it before. A key event says nothing of when the key was pressed, only when it is
//! handled: one pressed while the app was stalled is handled before the second frame after the
//! stall, and so still counts as too early.
//!
//! Known limits: both Enter keys are one key here, so one let go ends the press of the other; and on
//! X11 a held Space composed with a dead key, or a repeat delay set to more than [`UNHEARD`], can
//! pass for a press.
//!
//! | What is handled                                | confirms | cancels |
//! |------------------------------------------------|----------|---------|
//! | the mouse, or an action no key asked for       | yes      | yes     |
//! | a known key pressed since the dialog settled   | yes      | yes     |
//! | any other key pressed since it was first drawn | no       | yes     |
//! | a key down since before that, or a release or marked repeat with no press | no | no |
//! | Escape                                         | –        | yes     |

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui_kit::*;

use super::confirm;

/// How long a dialog is fully visible before a key may confirm it.
pub(super) const SETTLE: Duration = Duration::from_millis(500);

/// How long after a window became active a key not heard of is taken to be up: a held one would have
/// repeated by then.
const UNHEARD: Duration = Duration::from_secs(2);

/// One press of a key, its repeats and its release included.
#[derive(Clone, Copy)]
struct Press {
    /// When it was first heard; `None` when all that was heard is its end or a marked repeat.
    at: Option<Instant>,
    known: bool,
}

impl Press {
    /// One that began at a time unknown, before anything was heard of it.
    const UNSEEN: Press = Press {
        at: None,
        known: false,
    };
}

enum Heard {
    Down(Press),
    Up,
}

#[derive(Default)]
struct Keys {
    /// A window became active, and [`UNHEARD`] is not over: a key not heard of may be down.
    unsure: bool,
    /// Which time a window became active: the wait of an earlier one no longer counts.
    turn: u64,
    /// What was heard of each key since; nothing of those not in it.
    heard: HashMap<String, Heard>,
    /// The key pressed last: what a focused button may act on.
    last: Option<String>,
    /// The key whose press or release is being handled, and that press.
    handling: Option<(String, Press)>,
    /// Whether what is being handled began its press.
    began: bool,
}

impl Global for Keys {}

impl Keys {
    /// A window became active: whatever is down now was pressed somewhere else. Which time it is.
    fn activated(&mut self) -> u64 {
        self.heard.clear();
        self.last = None;
        self.unsure = true;
        self.turn += 1;
        self.turn
    }

    /// [`UNHEARD`] is over since the activation `turn`.
    fn unheard_over(&mut self, turn: u64) {
        self.unsure &= self.turn != turn;
    }

    fn pressed(&mut self, key: &str, modified: bool, now: Instant) {
        let (press, began) = match self.heard.get(key) {
            Some(Heard::Down(press)) => (*press, false),
            heard => {
                let known = !modified && (heard.is_some() || !self.unsure);
                let at = Some(now);
                (Press { at, known }, true)
            }
        };
        self.began = began;
        self.last = Some(key.to_owned());
        self.heard.insert(key.to_owned(), Heard::Down(press));
        self.handling = Some((key.to_owned(), press));
    }

    /// The platform marks the press being handled as a repeat.
    fn marked_repeat(&mut self, key: &str) {
        if self.began {
            self.heard
                .insert(key.to_owned(), Heard::Down(Press::UNSEEN));
            self.handling = Some((key.to_owned(), Press::UNSEEN));
        }
    }

    fn released(&mut self, key: &str) {
        let mut press = match self.heard.insert(key.to_owned(), Heard::Up) {
            Some(Heard::Down(press)) => press,
            _ => Press::UNSEEN,
        };
        // Not the key pressed on whatever acts on this.
        press.known &= self.last.as_deref() == Some(key);
        self.handling = Some((key.to_owned(), press));
    }
}

/// Notes every key press and release from here on, in windows opened from here on. Call once at
/// startup.
pub(super) fn init(cx: &mut App) {
    cx.intercept_keystrokes(|event, _, cx| {
        let now = cx.background_executor().now();
        let Keystroke { key, modifiers, .. } = event.keystroke.clone();
        cx.default_global::<Keys>()
            .pressed(&key, modifiers.modified(), now);
        forget_after_this(cx);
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
            if !window.is_window_active() {
                return;
            }
            confirm::settle_anew(window, cx);
            let turn = cx.default_global::<Keys>().activated();
            window
                .spawn(cx, async move |cx| {
                    if waited(UNHEARD, cx).await {
                        let _ = cx.update(|_, cx| cx.default_global::<Keys>().unheard_over(turn));
                    }
                })
                .detach();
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
                    cx.default_global::<Keys>()
                        .marked_repeat(&event.keystroke.key);
                }
            })
            .capture_key_up(|event, _, cx| released(&event.keystroke.key, cx))
            .child(surface)
    }
}

/// Notes that `key` was let go. A button acts on the release, after this.
pub(in crate::ui) fn released(key: &str, cx: &mut App) {
    cx.default_global::<Keys>().released(key);
    forget_after_this(cx);
}

/// What is being handled is over with this event.
fn forget_after_this(cx: &mut App) {
    cx.defer(|cx| {
        let keys = cx.default_global::<Keys>();
        keys.handling = None;
        keys.began = false;
    });
}

/// The key being handled now, if one is, and its press.
fn handled(cx: &App) -> Option<(&str, Press)> {
    let (key, press) = cx.try_global::<Keys>()?.handling.as_ref()?;
    Some((key, *press))
}

/// Since when a dialog is on screen.
#[derive(Default)]
pub(super) struct Shown {
    /// When it was first drawn on top.
    drawn: Cell<Option<Instant>>,
    /// Since when a key may confirm it.
    settled: Cell<Option<Instant>>,
    /// Which time it was drawn anew: the waits of an earlier one no longer count.
    turn: Cell<u64>,
}

impl Shown {
    /// It is being drawn: the first time counts. It is fully visible `fade` later, and settles only
    /// in front.
    pub(super) fn draw(self: &Rc<Self>, fade: Duration, window: &Window, cx: &App) {
        if self.drawn.get().is_some() {
            return;
        }
        self.drawn.set(Some(cx.background_executor().now()));
        if !in_front(window, cx) {
            return;
        }
        let (shown, turn) = (Rc::downgrade(self), self.turn.get());
        window
            .spawn(cx, async move |cx| {
                if !waited(fade, cx).await || !waited(SETTLE, cx).await {
                    return;
                }
                let _ = cx.update(|window, cx| {
                    if let Some(shown) = shown.upgrade()
                        && shown.turn.get() == turn
                        && in_front(window, cx)
                    {
                        shown.settled.set(Some(cx.background_executor().now()));
                    }
                });
            })
            .detach();
    }

    /// It counts as drawn anew, from its next frame.
    pub(super) fn again(&self) {
        self.drawn.set(None);
        self.settled.set(None);
        self.turn.set(self.turn.get() + 1);
    }

    /// Whether what is being handled now is a key that may not confirm it. A click, or an action
    /// no key asked for, always may.
    pub(super) fn refuses_confirm(&self, cx: &App) -> bool {
        handled(cx).is_some_and(|(_, press)| !press.known || before(press, self.settled.get()))
    }

    /// Whether what is being handled now is a key that may not cancel it either: one down since
    /// before it was drawn. Escape always may.
    pub(super) fn refuses_cancel(&self, cx: &App) -> bool {
        handled(cx).is_some_and(|(key, press)| key != "escape" && before(press, self.drawn.get()))
    }
}

/// Whether `press` began before `time`, or that is not known.
fn before(press: Press, time: Option<Instant>) -> bool {
    press
        .at
        .zip(time)
        .is_none_or(|(pressed, time)| pressed < time)
}

/// Whether `window` is the one in front, where its dialogs are read and its keys go.
fn in_front(window: &Window, cx: &App) -> bool {
    window.is_window_active() || is_driven(cx)
}

/// Whether tests drive this app over the automation channel, whose keys reach its window without
/// it being in front.
#[cfg(feature = "automation")]
fn is_driven(cx: &App) -> bool {
    cx.has_global::<super::automation::MainWindow>()
}

#[cfg(not(feature = "automation"))]
fn is_driven(_: &App) -> bool {
    false
}

/// Waits for `time`, then for two frames ([`after_two_frames`]). `false` once the window closed.
async fn waited(time: Duration, cx: &mut AsyncWindowContext) -> bool {
    cx.background_executor().timer(time).await;
    let (presented, seen) = async_channel::bounded(1);
    let asked = cx.update(|window, _| {
        after_two_frames(window, move |_| {
            let _ = presented.try_send(());
        })
    });
    asked.is_ok() && seen.recv().await.is_ok()
}

/// Runs `then` once a frame drawn from now on has been presented and another one came. What was
/// waiting to be handled while the app was stalled is handled in between.
fn after_two_frames(window: &mut Window, then: impl FnOnce(&mut App) + 'static) {
    window.on_next_frame(|window, _| {
        window.on_next_frame(|_, cx| then(cx));
        window.refresh();
    });
    window.refresh();
}

/// Lets the dialog open in `window` settle in front, and any key be known, as time and frames do.
#[cfg(test)]
pub(in crate::ui) fn settle(cx: &mut TestAppContext, window: AnyWindowHandle) {
    use gpui_kit::test::TestWindowExt as _;
    cx.update_window(window, |_, window, _| window.activate_window())
        .unwrap();
    cx.run_until_parked();
    for _ in 0..4 {
        cx.executor().advance_clock(UNHEARD);
        for _ in 0..3 {
            cx.run_until_parked();
            cx.update_window(window, |_, window, cx| {
                window.simulate_next_frame(cx);
                window.render_frame(cx);
            })
            .unwrap();
        }
    }
    cx.run_until_parked();
}

#[cfg(test)]
#[path = "confirm_keys_tests.rs"]
mod tests;
