//! Tests for the text size (View > Bigger Text, Smaller Text, Actual Size): the steps and their
//! range, the size reaching `text_xs` and `text_sm` in a drawn window, and the menu actions on a
//! real core, written to `settings.toml` and kept across an appearance change.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use flint_core::{Appearance, CoreConfig, CoreHandle, Settings};
use gpui_kit::component::{ActiveTheme as _, ThemeMode};
use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, Context, Entity, IntoElement,
    ParentElement as _, Point, Render, Styled as _, TestAppContext, Window, WindowBounds,
    WindowOptions, canvas, div, px, size,
};

use super::clusters::ClustersModel;
use super::registry::{AppearanceDark, BiggerText, SmallerText};
use super::text_size::{self, Step, Steps, at_base, mono_size, stepped};
use super::theme;
use super::ui_state::UiState;
use super::workspace::Workspace;

const WAIT: Duration = Duration::from_secs(10);

#[test]
fn steps_move_one_pixel_within_the_range() {
    assert_eq!(stepped(15, Step::Bigger), 16);
    assert_eq!(stepped(15, Step::Smaller), 14);
    assert_eq!(stepped(19, Step::Actual), 15);
    // The ends hold.
    assert_eq!(stepped(22, Step::Bigger), 22);
    assert_eq!(stepped(11, Step::Smaller), 11);
    // A size out of range (a hand-edited file) steps from the nearest end.
    assert_eq!(stepped(40, Step::Smaller), 21);
    assert_eq!(stepped(0, Step::Bigger), 12);
}

// Quick presses add up before their writes come back, and each write that comes back moves the
// size one way only: no step back to an older size.
#[test]
fn quick_steps_add_up_and_their_writes_never_go_back() {
    let steps = Steps::new(15);
    assert_eq!(steps.step(Step::Bigger), 16);
    assert_eq!(steps.step(Step::Bigger), 17);
    assert_eq!(steps.step(Step::Bigger), 18);
    assert!(steps.saved(16));
    assert!(steps.saved(17));
    assert!(steps.saved(18));
    assert!(!steps.saved(18), "the same size again changes nothing");
    // Another change of the model, mid-steps, reports the saved size again: the steps hold.
    assert_eq!(steps.step(Step::Bigger), 19);
    assert!(!steps.saved(18));
    assert_eq!(steps.step(Step::Bigger), 20);
    assert!(steps.saved(19));
    assert!(steps.saved(20));
    // An edit of the file is where the next step starts.
    assert!(steps.saved(13));
    assert_eq!(steps.step(Step::Smaller), 12);
}

#[test]
fn the_monospace_size_follows_the_base_size() {
    assert_eq!(mono_size(15), 12.);
    // Every step changes it.
    let sizes: Vec<f32> = (11..=22).map(mono_size).collect();
    assert!(sizes.windows(2).all(|w| w[0] < w[1]), "{sizes:?}");
    assert_eq!(text_size::BASE, 15.);
    assert_eq!(at_base(30.), gpui_kit::rems(2.));
}

/// The font sizes `text_xs` and `text_sm` resolve to where they are drawn.
struct Probe {
    xs: Rc<Cell<f32>>,
    sm: Rc<Cell<f32>>,
    row: Rc<Cell<f32>>,
}

impl Render for Probe {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let record = |cell: Rc<Cell<f32>>| {
            canvas(
                move |_, window, _| {
                    let size = window.text_style().font_size.to_pixels(window.rem_size());
                    cell.set(f32::from(size));
                },
                |_, _, _, _| {},
            )
            .size(px(4.))
        };
        let row = self.row.clone();
        div()
            .size_full()
            .child(div().text_xs().child(record(self.xs.clone())))
            .child(div().text_sm().child(record(self.sm.clone())))
            .child(
                div().h(at_base(super::list::ROW_HEIGHT)).child(
                    canvas(
                        move |bounds, _, _| row.set(f32::from(bounds.size.height)),
                        |_, _, _, _| {},
                    )
                    .size_full(),
                ),
            )
    }
}

// The base size is the window's rem size, so every text size and rem length follows it.
#[gpui_kit::test]
fn the_base_size_reaches_small_text_and_row_heights(cx: &mut TestAppContext) {
    let (xs, sm, row) = (Rc::default(), Rc::default(), Rc::default());
    let window = cx.update(|cx| {
        gpui_kit::init(cx);
        theme::init(ThemeMode::Light, cx);
        let probe = Probe {
            xs: Rc::clone(&xs),
            sm: Rc::clone(&sm),
            row: Rc::clone(&row),
        };
        gpui_kit::open_window(WindowOptions::default(), cx, |_, cx| cx.new(|_| probe)).unwrap()
    });
    let draw = |cx: &mut TestAppContext| {
        cx.run_until_parked();
        cx.update_window(window.0, |_, window, cx| window.render_frame(cx))
            .unwrap();
    };

    draw(cx);
    assert_eq!(cx.update(|cx| cx.theme().font_size), px(15.));
    assert_eq!(xs.get(), 15. * 0.75);
    assert_eq!(sm.get(), 15. * 0.875);
    assert_eq!(row.get(), 30.);

    cx.update(|cx| text_size::show(18, cx));
    draw(cx);
    assert_eq!(xs.get(), 18. * 0.75);
    assert_eq!(sm.get(), 18. * 0.875);
    assert_eq!(row.get(), 36.);
    assert_eq!(cx.update(|cx| cx.theme().mono_font_size), px(18. * 0.8));

    // Out of range, it is kept within it.
    cx.update(|cx| text_size::show(90, cx));
    draw(cx);
    assert_eq!(sm.get(), 22. * 0.875);
}

fn open(cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<ClustersModel>, tempfile::TempDir) {
    cx.executor().allow_parking();
    let dir = tempfile::tempdir().unwrap();
    let core = CoreHandle::start(CoreConfig {
        config_dir: dir.path().to_owned(),
        settings: Settings::default(),
        settings_error: None,
        kubeconfig_base: Vec::new(),
        home: None,
        watch_files: false,
        watch_timing: Default::default(),
    })
    .unwrap();
    let config_dir = dir.path().to_owned();
    let (window, model) = cx.update(|cx| {
        gpui_kit::init(cx);
        theme::init(ThemeMode::Light, cx);
        super::registry::init(cx);
        let model = cx.new(|cx| ClustersModel::new(core, Settings::default(), None, cx));
        super::install_menus(Appearance::System, cx);
        super::handle_appearance_menu(&model, cx);
        text_size::install(&model, cx);
        let ws_model = model.clone();
        let window = gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(1000.), px(600.)),
                })),
                ..Default::default()
            },
            cx,
            |window, cx| {
                cx.new(|cx| {
                    Workspace::new(ws_model, UiState::load(config_dir), None, None, window, cx)
                })
            },
        )
        .unwrap();
        (window.0, model)
    });
    (window, model, dir)
}

/// Whether the window draws at `size` and the model holds it as the setting.
fn at(
    model: &Entity<ClustersModel>,
    size: u32,
) -> impl FnMut(&mut Window, &mut App) -> bool + use<> {
    let model = model.clone();
    move |window, cx| {
        window.rem_size() == px(size as f32)
            && cx.theme().font_size == px(size as f32)
            && model.read(cx).settings.text_size_px() == size
    }
}

fn saved(dir: &tempfile::TempDir) -> u32 {
    flint_core::settings::load_settings(dir.path())
        .unwrap()
        .text_size_px()
}

// covers UP-165: the menu's steps apply to the window at once, are written to settings.toml (so the next start
// opens at that size) and survive an appearance change, which loads the theme again.
#[gpui_kit::test]
async fn text_size_steps_apply_live_and_are_remembered(cx: &mut TestAppContext) {
    let (window, model, dir) = open(cx);
    cx.wait_for(window, WAIT, at(&model, 15)).await;

    cx.update(|cx| cx.dispatch_action(&BiggerText));
    cx.update(|cx| cx.dispatch_action(&BiggerText));
    cx.wait_for(window, WAIT, at(&model, 17)).await;
    assert_eq!(saved(&dir), 17);
    assert_eq!(cx.update(|cx| cx.theme().mono_font_size), px(17. * 0.8));

    cx.update(|cx| cx.dispatch_action(&AppearanceDark));
    cx.wait_for(window, WAIT, |_, cx| cx.theme().mode.is_dark())
        .await;
    cx.wait_for(window, WAIT, at(&model, 17)).await;

    for _ in 0..5 {
        cx.update(|cx| cx.dispatch_action(&SmallerText));
    }
    cx.wait_for(window, WAIT, at(&model, 12)).await;
    assert_eq!(saved(&dir), 12);

    // The same action by name, as the palette and automation send it.
    cx.update_window(window, |_, window, cx| {
        super::registry::dispatch("flint::ActualSize", serde_json::Value::Null, window, cx)
    })
    .unwrap()
    .unwrap();
    cx.wait_for(window, WAIT, at(&model, 15)).await;
    assert_eq!(saved(&dir), 15);
}

// A size that arrives as a settings change, not from a step here, is shown too.
#[gpui_kit::test]
async fn a_text_size_from_a_settings_change_is_shown(cx: &mut TestAppContext) {
    let (window, model, dir) = open(cx);
    cx.wait_for(window, WAIT, at(&model, 15)).await;
    model.update(cx, |m, _| m.set_text_size(20));
    cx.wait_for(window, WAIT, at(&model, 20)).await;
    assert_eq!(saved(&dir), 20);
}
