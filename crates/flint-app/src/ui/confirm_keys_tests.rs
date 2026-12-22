//! Which key presses may answer a confirmation, over real key-down, repeat and key-up events. That
//! none reaches a write from a terminal is in `write_confirm_tests.rs`.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, InputEvent as _, KeyDownEvent, KeyUpEvent, Keystroke,
    TestAppContext, WindowOptions,
};

use super::SETTLE;
use crate::ui::confirm::{self, DialogText};
use crate::ui::registry;
use crate::ui::write_binding::ConnectionGuard;

fn window(cx: &mut TestAppContext) -> AnyWindowHandle {
    cx.update(|cx| {
        gpui_kit::init(cx);
        registry::init(cx);
        gpui_kit::open_window(WindowOptions::default(), cx, |_, cx| {
            cx.new(|_| gpui_kit::Empty)
        })
        .unwrap()
        .0
    })
}

fn draw(cx: &mut TestAppContext, window: AnyWindowHandle) {
    cx.run_until_parked();
    cx.update_window(window, |_, window, cx| window.render_frame(cx))
        .unwrap();
}

fn down(cx: &mut TestAppContext, window: AnyWindowHandle, key: &'static str, is_held: bool) {
    let event = KeyDownEvent {
        keystroke: Keystroke::parse(key).unwrap(),
        is_held,
        prefer_character_input: false,
    };
    cx.update_window(window, |_, window, cx| {
        window.dispatch_event(event.to_platform_input(), cx)
    })
    .unwrap();
    draw(cx, window);
}

fn up(cx: &mut TestAppContext, window: AnyWindowHandle, key: &'static str) {
    let keystroke = Keystroke::parse(key).unwrap();
    cx.update_window(window, |_, window, cx| {
        window.dispatch_event(KeyUpEvent { keystroke }.to_platform_input(), cx)
    })
    .unwrap();
    draw(cx, window);
}

fn wait(cx: &mut TestAppContext, window: AnyWindowHandle, time: Duration) {
    cx.executor().advance_clock(time);
    draw(cx, window);
}

fn text(title: &str, default_cancel: bool) -> DialogText {
    DialogText {
        title: title.into(),
        text: format!("{title} says this."),
        ok: "Go".into(),
        cancel: "Cancel".into(),
        id: "test-description",
        default_cancel,
    }
}

/// Opens the confirmation of a write, which notes `title` in `answers` once confirmed.
fn open_write(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    title: &'static str,
    default_cancel: bool,
    answers: &Rc<RefCell<Vec<&'static str>>>,
) {
    let answers = answers.clone();
    cx.update_window(window, |_, window, cx| {
        confirm::open_pinned_guarded(
            window,
            cx,
            text(title, default_cancel),
            0,
            None,
            ConnectionGuard::always(),
            move |_, _| {
                answers.borrow_mut().push(title);
                true
            },
        )
    })
    .unwrap();
    draw(cx, window);
}

fn is_open(cx: &mut TestAppContext, window: AnyWindowHandle) -> bool {
    cx.update_window(window, |_, window, cx| confirm::any_open(window, cx))
        .unwrap()
}

// covers #1404: where Enter cancels, Space on an OK reached by Tab confirms, but not when it was
// pressed too early; Enter and Escape cancel at once.
#[gpui_kit::test]
async fn space_on_a_deliberate_ok_waits_too(cx: &mut TestAppContext) {
    let window = window(cx);
    let answers = Rc::default();
    for key in ["enter", "escape"] {
        open_write(cx, window, "Delete", true, &answers);
        down(cx, window, key, false);
        up(cx, window, key);
        assert!(!is_open(cx, window), "{key} cancels at once");
    }
    open_write(cx, window, "Delete", true, &answers);
    down(cx, window, "shift-tab", false);
    up(cx, window, "shift-tab");
    down(cx, window, "space", false);
    wait(cx, window, SETTLE * 2);
    down(cx, window, "space", true);
    up(cx, window, "space");
    assert!(is_open(cx, window) && answers.borrow().is_empty());
    down(cx, window, "space", false);
    up(cx, window, "space");
    assert_eq!(*answers.borrow(), ["Delete"]);
}

// covers #1404: a key still down from answering one confirmation does not answer the one under it.
#[gpui_kit::test]
async fn one_press_answers_one_dialog(cx: &mut TestAppContext) {
    let window = window(cx);
    let answers = Rc::default();
    open_write(cx, window, "under", false, &answers);
    open_write(cx, window, "over", false, &answers);
    wait(cx, window, SETTLE);
    down(cx, window, "enter", false);
    assert_eq!(*answers.borrow(), ["over"]);
    wait(cx, window, SETTLE * 2);
    down(cx, window, "enter", true);
    up(cx, window, "enter");
    assert_eq!(*answers.borrow(), ["over"]);
    down(cx, window, "enter", false);
    up(cx, window, "enter");
    assert_eq!(*answers.borrow(), ["over", "under"]);
}

// covers #1404: no key chooses the third answer too early either; the mouse chooses it at once.
#[gpui_kit::test]
async fn the_third_answer_waits_for_keys_only(cx: &mut TestAppContext) {
    let window = window(cx);
    for (key, waits) in [("enter", true), ("space", true), ("", false)] {
        let chosen = Rc::new(Cell::new(false));
        let set = chosen.clone();
        cx.update_window(window, |_, window, cx| {
            confirm::open_with_alternative(
                window,
                cx,
                text("Save?", false),
                "Discard".to_owned(),
                |_, _| {},
                move |_, _| set.set(true),
            )
        })
        .unwrap();
        draw(cx, window);
        if waits {
            for _ in 0..2 {
                down(cx, window, "tab", false);
                up(cx, window, "tab");
            }
            down(cx, window, key, false);
            up(cx, window, key);
            assert!(!chosen.get() && is_open(cx, window), "{key}: too early");
            wait(cx, window, SETTLE);
            down(cx, window, key, false);
            up(cx, window, key);
        } else {
            cx.update_window(window, |_, window, cx| window.click("alternative", cx))
                .unwrap();
        }
        draw(cx, window);
        assert!(chosen.get() && !is_open(cx, window), "{key}");
    }
}

// covers #1404: a gated confirmation says what Enter does beside its note, and nothing of it
// while it is blocked.
#[gpui_kit::test]
async fn a_gated_footer_says_what_enter_does(cx: &mut TestAppContext) {
    let window = window(cx);
    let blocked = Rc::new(Cell::new(true));
    let read = blocked.clone();
    cx.update_window(window, |_, window, cx| {
        let content = cx.new(|_| gpui_kit::Empty).into();
        confirm::open_gated_guarded(
            window,
            cx,
            text("Choose", false),
            content,
            ConnectionGuard::always(),
            move |_| confirm::ConfirmState {
                note: "Runs on 1 of 2 clusters.".to_owned(),
                blocked: read.get(),
            },
            |_, _| true,
        )
    })
    .unwrap();
    let says = |cx: &mut TestAppContext, id: &'static str| {
        cx.update_window(window, |_, window, cx| {
            window.refresh();
            window.render_frame(cx);
            window
                .try_find(id)
                .and_then(|e| e.label().map(str::to_owned))
        })
        .unwrap()
    };
    let note = Some("Runs on 1 of 2 clusters.");
    assert_eq!(says(cx, "confirm-footer-note").as_deref(), note);
    assert_eq!(says(cx, "confirm-enter-hint"), None);
    blocked.set(false);
    assert_eq!(says(cx, "confirm-footer-note").as_deref(), note);
    assert_eq!(
        says(cx, "confirm-enter-hint").as_deref(),
        Some("Enter confirms")
    );
}
