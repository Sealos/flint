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
pub fn mono_size(size: u32) -> f32 {
    (size as f32 * 0.8).round()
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

/// The base size the theme draws at, in pixels.
pub fn shown(cx: &App) -> u32 {
    f32::from(Theme::global(cx).font_size).round() as u32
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

/// Handles Bigger Text, Smaller Text and Actual Size: the step shows at once and is written to
/// the `text_size` setting. A change of the setting (a step, or an edit of `settings.toml`) is
/// shown in every window.
pub fn install(model: &Entity<ClustersModel>, cx: &mut App) {
    fn apply(model: &Entity<ClustersModel>, step: Step, cx: &mut App) {
        // From what is shown, so quick presses add up before the setting comes back.
        let size = stepped(shown(cx), step);
        show(size, cx);
        model.update(cx, |m, _| m.set_text_size(size));
    }
    let m = model.clone();
    cx.on_action(move |_: &BiggerText, cx| apply(&m, Step::Bigger, cx));
    let m = model.clone();
    cx.on_action(move |_: &SmallerText, cx| apply(&m, Step::Smaller, cx));
    let m = model.clone();
    cx.on_action(move |_: &ActualSize, cx| apply(&m, Step::Actual, cx));
    let saved = Rc::new(Cell::new(model.read(cx).settings.text_size_px()));
    show(saved.get(), cx);
    cx.observe(model, move |model, cx| {
        let size = model.read(cx).settings.text_size_px();
        if saved.replace(size) != size {
            show(size, cx);
        }
    })
    .detach();
}
