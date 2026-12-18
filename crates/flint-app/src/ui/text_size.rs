//! The text size (View > Bigger Text, Smaller Text, Actual Size): one base size in pixels, the
//! `text_size` setting, that every window's text follows.
//!
//! The base size is the theme's font size, which gpui-component makes each window's rem size,
//! so `text_xs`, `text_sm` and every other rem length scale with it. The monospace size of the
//! shell and log tabs follows at the same ratio. Lengths that must hold a line of text (row
//! heights, column widths) are written as their size at [`BASE`] and scaled with [`at_base`]
//! or [`zoom`], never as fixed pixels.
//!
//! A step applies at once to every window and is written to `settings.toml`, so the next start
//! opens at the same size; an edit of the file applies too.

// module-tests: text_size_tests.rs

use std::cell::Cell;
use std::rc::Rc;

use flint_core::settings::{DEFAULT_TEXT_SIZE, TEXT_SIZE_RANGE, clamp_text_size};
use gpui_kit::component::Theme;
use gpui_kit::{App, Entity, Rems, Window, px, rems};

use super::clusters::ClustersModel;
use super::registry::{ActualSize, BiggerText, SmallerText};

/// The default base text size, in pixels: what lengths written for [`at_base`] are measured at.
pub const BASE: f32 = DEFAULT_TEXT_SIZE as f32;

/// The monospace size for a base size: 12 px at the default 15 px, as the theme files set it.
/// Not rounded, so every step changes the shell and log text too.
pub fn mono_size(size: u32) -> f32 {
    size as f32 * 0.8
}

/// One step of the View menu's text size items.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Bigger,
    Smaller,
    Actual,
}

/// The size `step` leads to from `current`, kept within [`TEXT_SIZE_RANGE`]: one pixel at a time,
/// or back to the default.
pub fn stepped(current: u32, step: Step) -> u32 {
    let current = clamp_text_size(current);
    match step {
        Step::Bigger => (current + 1).min(*TEXT_SIZE_RANGE.end()),
        Step::Smaller => current.saturating_sub(1).max(*TEXT_SIZE_RANGE.start()),
        Step::Actual => DEFAULT_TEXT_SIZE,
    }
}

/// A length given as its size at the default text size, scaled with the window's text size.
pub fn at_base(px_at_base: f32) -> Rems {
    rems(px_at_base / BASE)
}

/// How much bigger than the default the window's text is drawn: 1 at the default size.
pub fn zoom(window: &Window) -> f32 {
    f32::from(window.rem_size()) / BASE
}

/// Sets the app's default base size on a theme `theme::init` did not install (gpui-component's
/// own is 16 px), as views drawn without Flint's themes in tests need: lengths written for
/// [`at_base`] then come out at the sizes they are written at.
#[cfg(test)]
pub fn use_default_for_test(cx: &mut App) {
    Theme::update(cx, |theme| theme.font_size = px(BASE));
}

/// Draws every window at `size` (kept within [`TEXT_SIZE_RANGE`]), in both themes, so a later
/// appearance change keeps it. Does nothing when it already shows, so it is cheap to call on
/// every settings change.
pub fn show(size: u32, cx: &mut App) {
    let size = clamp_text_size(size);
    let theme = Theme::global(cx);
    let ui = size as f32;
    let mono = mono_size(size);
    let set = |config: &gpui_kit::component::ThemeConfig| {
        let mut config = config.clone();
        config.font_size = Some(ui);
        config.mono_font_size = Some(mono);
        Rc::new(config)
    };
    if theme.font_size == px(ui) && theme.light_theme.font_size == Some(ui) {
        return;
    }
    let (light, dark, mode) = (set(&theme.light_theme), set(&theme.dark_theme), theme.mode);
    let theme = Theme::global_mut(cx);
    theme.light_theme = light;
    theme.dark_theme = dark;
    // Loads the current mode's theme again, now with the new sizes, and redraws every window.
    Theme::change(mode, None, cx);
}

/// Handles Bigger Text, Smaller Text and Actual Size: each step is written to the `text_size`
/// setting, and a change of the setting (a step, or an edit of `settings.toml`) is shown in every
/// window. A step shows once it is written, so while `settings.toml` cannot be written nothing
/// changes on screen that the next start would not keep.
pub fn install(model: &Entity<ClustersModel>, cx: &mut App) {
    let steps = Rc::new(Steps::new(model.read(cx).settings.text_size_px()));
    for step in [Step::Bigger, Step::Smaller, Step::Actual] {
        let (model, steps) = (model.clone(), Rc::clone(&steps));
        let apply = move |cx: &mut App| {
            let size = steps.step(step);
            model.update(cx, |m, _| m.set_text_size(size));
        };
        match step {
            Step::Bigger => cx.on_action(move |_: &BiggerText, cx| apply(cx)),
            Step::Smaller => cx.on_action(move |_: &SmallerText, cx| apply(cx)),
            Step::Actual => cx.on_action(move |_: &ActualSize, cx| apply(cx)),
        };
    }
    show(steps.saved.get(), cx);
    cx.observe(model, move |model, cx| {
        let size = model.read(cx).settings.text_size_px();
        if steps.saved(size) {
            show(size, cx);
        }
    })
    .detach();
}

/// The steps asked for and the size saved, so quick presses add up before their writes come back.
pub struct Steps {
    /// The size the last step asked for, or the saved one.
    target: Cell<u32>,
    /// Sizes asked for whose writes have not come back yet, oldest first.
    pending: std::cell::RefCell<std::collections::VecDeque<u32>>,
    saved: Cell<u32>,
}

impl Steps {
    pub fn new(saved: u32) -> Self {
        Steps {
            target: Cell::new(saved),
            pending: Default::default(),
            saved: Cell::new(saved),
        }
    }

    /// The size `step` asks for, from the last one asked for.
    pub fn step(&self, step: Step) -> u32 {
        let size = stepped(self.target.get(), step);
        self.target.set(size);
        self.pending.borrow_mut().push_back(size);
        size
    }

    /// Records the saved size: whether it changed. A size no step asked for (an edit of the
    /// file) becomes where the next step starts from.
    pub fn saved(&self, size: u32) -> bool {
        // The model also changes for other reasons: an unchanged size says nothing of the steps.
        if size == self.saved.get() {
            return false;
        }
        let mut pending = self.pending.borrow_mut();
        match pending.iter().position(|&p| p == size) {
            Some(at) => {
                pending.drain(..=at);
            }
            None => {
                pending.clear();
                self.target.set(size);
            }
        }
        self.saved.replace(size) != size
    }
}
