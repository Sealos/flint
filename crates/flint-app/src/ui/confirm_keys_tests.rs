//! Which key presses may answer a confirmation, over real key-down, repeat and key-up events. That
//! none reaches a write from a terminal is in `write_confirm_tests.rs`.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Context, FocusHandle, InputEvent as _,
    InteractiveElement as _, IntoElement, KeyDownEvent, KeyUpEvent, Keystroke, Render, Styled as _,
    TestAppContext, Window, WindowOptions, div,
};

use super::SETTLE;
use crate::ui::confirm::{self, DialogText};
use crate::ui::registry;
use crate::ui::write_binding::ConnectionGuard;

/// What has focus behind the dialogs, as something in a workspace always has.
struct Behind(FocusHandle);

impl Render for Behind {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size_full().track_focus(&self.0)
    }
}

fn window(cx: &mut TestAppContext) -> AnyWindowHandle {
    let window = cx.update(|cx| {
        gpui_kit::init(cx);
        registry::init(cx);
        gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
            let focus = cx.focus_handle();
            focus.focus(window, cx);
            cx.new(|_| Behind(focus))
        })
        .unwrap()
        .0
    });
    cx.update_window(window, |_, window, _| window.activate_window())
        .unwrap();
    settle(cx, window);
    window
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

/// The next frame comes, after the one drawn last was presented.
fn frame(cx: &mut TestAppContext, window: AnyWindowHandle) {
    cx.update_window(window, |_, window, cx| window.simulate_next_frame(cx))
        .unwrap();
    draw(cx, window);
}

/// Time passes, and frames come, until the open dialog takes keys and any key is known.
fn settle(cx: &mut TestAppContext, window: AnyWindowHandle) {
    for _ in 0..4 {
        wait(cx, window, Duration::from_secs(2));
        for _ in 0..3 {
            frame(cx, window);
        }
    }
}

/// `ms` pass, with a frame every tenth of a second.
fn pass(cx: &mut TestAppContext, window: AnyWindowHandle, ms: u64) {
    for _ in 0..ms / 100 {
        wait(cx, window, Duration::from_millis(100));
        frame(cx, window);
    }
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
    settle(cx, window);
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
    settle(cx, window);
    down(cx, window, "enter", false);
    assert_eq!(*answers.borrow(), ["over"]);
    settle(cx, window);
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
            settle(cx, window);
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

fn is_active(cx: &mut TestAppContext, window: AnyWindowHandle) -> bool {
    cx.update_window(window, |_, window, _| window.is_window_active())
        .unwrap()
}

/// Switches to another application.
fn switch_away(cx: &mut TestAppContext, window: AnyWindowHandle) {
    assert!(is_active(cx, window));
    gpui_kit::VisualTestContext::from_window(window, cx).deactivate_window();
    assert!(!is_active(cx, window));
}

/// Switches back, without a key heard since.
fn switch_back(cx: &mut TestAppContext, window: AnyWindowHandle) {
    cx.update_window(window, |_, window, _| window.activate_window())
        .unwrap();
    draw(cx, window);
    assert!(is_active(cx, window));
}

fn switch_away_and_back(cx: &mut TestAppContext, window: AnyWindowHandle) {
    switch_away(cx, window);
    switch_back(cx, window);
}

/// covers #1404: a key held down in another application as this window becomes active confirms
/// nothing, however late its first repeat comes within two seconds, marked as one or not, nor do
/// its later repeats and its release; the next press does, at once.
async fn a_key_from_another_application_confirms_nothing(
    cx: &mut TestAppContext,
    key: &'static str,
) {
    let window = window(cx);
    let answers = Rc::default();
    let cases = [(0, false), (900, false), (900, true), (1_900, false)];
    for (n, (delay, marked)) in cases.into_iter().enumerate() {
        let case = format!("{key} after {delay} ms, marked {marked}");
        open_write(cx, window, "Scale", false, &answers);
        settle(cx, window);
        switch_away_and_back(cx, window);
        wait(cx, window, Duration::from_millis(delay));
        for _ in 0..30 {
            down(cx, window, key, marked);
            pass(cx, window, 100);
        }
        up(cx, window, key);
        assert_eq!(answers.borrow().len(), n, "{case}");
        assert!(is_open(cx, window), "{case}");
        down(cx, window, key, false);
        up(cx, window, key);
        assert_eq!(answers.borrow().len(), n + 1, "{case}: pressed again");
    }
}

#[gpui_kit::test]
async fn a_key_from_another_application_confirms_nothing_enter(cx: &mut TestAppContext) {
    a_key_from_another_application_confirms_nothing(cx, "enter").await;
}

#[gpui_kit::test]
async fn a_key_from_another_application_confirms_nothing_space(cx: &mut TestAppContext) {
    a_key_from_another_application_confirms_nothing(cx, "space").await;
}

/// covers #1404: two seconds after the window became active, with nothing heard of it, a key is
/// known to be up: its first press confirms.
async fn the_first_press_counts_two_seconds_after_a_switch(
    cx: &mut TestAppContext,
    key: &'static str,
) {
    let window = window(cx);
    let answers: Rc<RefCell<Vec<&'static str>>> = Rc::default();
    open_write(cx, window, "Scale", false, &answers);
    settle(cx, window);
    switch_away_and_back(cx, window);
    pass(cx, window, 1_900);
    down(cx, window, key, false);
    up(cx, window, key);
    assert!(answers.borrow().is_empty(), "just too soon");
    switch_away_and_back(cx, window);
    // And two more frames, so that nothing is left to be handled from before.
    pass(cx, window, 2_200);
    down(cx, window, key, false);
    up(cx, window, key);
    assert_eq!(*answers.borrow(), ["Scale"]);
}

#[gpui_kit::test]
async fn the_first_press_counts_two_seconds_after_a_switch_enter(cx: &mut TestAppContext) {
    the_first_press_counts_two_seconds_after_a_switch(cx, "enter").await;
}

#[gpui_kit::test]
async fn the_first_press_counts_two_seconds_after_a_switch_space(cx: &mut TestAppContext) {
    the_first_press_counts_two_seconds_after_a_switch(cx, "space").await;
}

// covers #1404: the release of an Enter held from another application, or of any key but the one
// pressed on the button, does not press the button for it.
#[gpui_kit::test]
async fn another_keys_release_presses_no_button(cx: &mut TestAppContext) {
    let window = window(cx);
    let answers: Rc<RefCell<Vec<&'static str>>> = Rc::default();
    open_write(cx, window, "Scale", false, &answers);
    settle(cx, window);
    switch_away_and_back(cx, window);
    pass(cx, window, 3_000);
    // Space is down on OK; the Enter let go now was never pressed here.
    down(cx, window, "space", false);
    up(cx, window, "enter");
    assert!(answers.borrow().is_empty() && is_open(cx, window));
    up(cx, window, "space");
    down(cx, window, "space", false);
    up(cx, window, "space");
    assert_eq!(*answers.borrow(), ["Scale"]);
}

/// covers #1404: the half second runs from the first frame that shows the dialog in full, and a key
/// pressed while the app stalls, which is handled only after, does not count as later than it was:
/// a stall right after the first frame, and one near the end of the wait.
async fn a_key_pressed_during_a_stall_confirms_nothing(cx: &mut TestAppContext, key: &'static str) {
    let window = window(cx);
    let answers: Rc<RefCell<Vec<&'static str>>> = Rc::default();
    for early in [true, false] {
        open_write(cx, window, "Scale", false, &answers);
        if !early {
            // Shown in full, and part of the half second gone.
            wait(cx, window, Duration::from_millis(250));
            frame(cx, window);
            frame(cx, window);
            wait(cx, window, SETTLE / 2);
        }
        // Nothing runs for three seconds, then what was pressed meanwhile is handled.
        cx.executor().advance_clock(Duration::from_secs(3));
        if !early {
            // The wait is over by the clock, and only one frame came since.
            frame(cx, window);
        }
        down(cx, window, key, false);
        up(cx, window, key);
        assert!(answers.borrow().is_empty(), "early {early}");
        assert!(is_open(cx, window), "early {early}");
        if early {
            down(cx, window, "escape", false);
            up(cx, window, "escape");
        }
    }
    settle(cx, window);
    down(cx, window, key, false);
    up(cx, window, key);
    assert_eq!(*answers.borrow(), ["Scale"]);
}

#[gpui_kit::test]
async fn a_key_pressed_during_a_stall_confirms_nothing_enter(cx: &mut TestAppContext) {
    a_key_pressed_during_a_stall_confirms_nothing(cx, "enter").await;
}

#[gpui_kit::test]
async fn a_key_pressed_during_a_stall_confirms_nothing_space(cx: &mut TestAppContext) {
    a_key_pressed_during_a_stall_confirms_nothing(cx, "space").await;
}

// covers #1404: a repeat whose press was never heard counts for no dialog, however late, where
// the platform marks it.
#[gpui_kit::test]
async fn a_marked_repeat_without_a_press_confirms_nothing(cx: &mut TestAppContext) {
    let window = window(cx);
    let answers = Rc::default();
    open_write(cx, window, "Scale", false, &answers);
    settle(cx, window);
    down(cx, window, "space", true);
    up(cx, window, "space");
    assert!(answers.borrow().is_empty() && is_open(cx, window));
    down(cx, window, "space", false);
    up(cx, window, "space");
    assert_eq!(*answers.borrow(), ["Scale"]);
}

// covers #1404: a release is heard with focus on the dialog itself (a click on the strip above
// it), outside its text and its buttons, so the next press counts.
#[gpui_kit::test]
async fn a_release_is_heard_with_focus_on_the_dialog(cx: &mut TestAppContext) {
    use gpui_kit::{Modifiers, VisualTestContext, point, px};
    let window = window(cx);
    let answers: Rc<RefCell<Vec<&'static str>>> = Rc::default();
    open_write(cx, window, "Scale", false, &answers);
    let focused = |cx: &mut TestAppContext| {
        cx.update_window(window, |_, window, cx| window.focused(cx))
            .unwrap()
    };
    let ok = focused(cx).expect("OK has focus");
    // Pressed too early, and let go once focus has moved.
    down(cx, window, "enter", false);
    VisualTestContext::from_window(window, cx)
        .simulate_click(point(px(300.), px(5.)), Modifiers::none());
    draw(cx, window);
    assert!(focused(cx).is_some_and(|now| now != ok));
    up(cx, window, "enter");
    settle(cx, window);
    assert!(answers.borrow().is_empty() && is_open(cx, window));
    // From there too Enter confirms, as the footer says.
    down(cx, window, "enter", false);
    up(cx, window, "enter");
    assert_eq!(*answers.borrow(), ["Scale"]);
}

// covers #1404: an Enter held from confirming one step does not cancel the plan that opens next,
// where Enter cancels; pressed again it does, at once, as Escape does.
#[gpui_kit::test]
async fn a_held_enter_does_not_cancel_the_next_question(cx: &mut TestAppContext) {
    let window = window(cx);
    let answers: Rc<RefCell<Vec<&'static str>>> = Rc::default();
    for key in ["enter", "escape"] {
        answers.borrow_mut().clear();
        open_write(cx, window, "Choose", false, &answers);
        settle(cx, window);
        down(cx, window, "enter", false);
        assert_eq!(*answers.borrow(), ["Choose"]);
        wait(cx, window, Duration::from_millis(50));
        open_write(cx, window, "Plan", true, &answers);
        for _ in 0..5 {
            down(cx, window, "enter", true);
            wait(cx, window, SETTLE / 2);
        }
        up(cx, window, "enter");
        assert!(is_open(cx, window), "the plan stays");
        down(cx, window, key, false);
        up(cx, window, key);
        assert!(!is_open(cx, window), "{key} cancels at once");
        assert_eq!(*answers.borrow(), ["Choose"]);
    }
}

// covers #1404: a question about a session, not a write, takes every key at once, a repeat too,
// though it is marked with its cluster.
#[gpui_kit::test]
async fn a_marked_question_answers_as_before(cx: &mut TestAppContext) {
    let window = window(cx);
    for (default_cancel, confirms) in [(false, true), (true, false)] {
        let confirmed = Rc::new(Cell::new(false));
        let set = confirmed.clone();
        down(cx, window, "enter", false);
        wait(cx, window, Duration::from_millis(50));
        cx.update_window(window, |_, window, cx| {
            confirm::open_marked(
                window,
                cx,
                text("End the shell?", default_cancel),
                |_| Vec::new(),
                move |_, _| set.set(true),
            )
        })
        .unwrap();
        draw(cx, window);
        down(cx, window, "enter", true);
        up(cx, window, "enter");
        assert!(!is_open(cx, window), "default_cancel {default_cancel}");
        assert_eq!(confirmed.get(), confirms);
    }
}

/// covers #1404: a repeat waiting behind a stall that spans the end of the two seconds after a
/// switch is handled late, and is no known press for that.
async fn a_stall_makes_no_key_known(cx: &mut TestAppContext, key: &'static str) {
    let window = window(cx);
    let answers: Rc<RefCell<Vec<&'static str>>> = Rc::default();
    open_write(cx, window, "Scale", false, &answers);
    settle(cx, window);
    switch_away_and_back(cx, window);
    // Long enough in front to be read, then nothing runs until after the two seconds.
    pass(cx, window, 1_500);
    cx.executor().advance_clock(Duration::from_secs(2));
    down(cx, window, key, false);
    up(cx, window, key);
    assert!(answers.borrow().is_empty() && is_open(cx, window));
    down(cx, window, key, false);
    up(cx, window, key);
    assert_eq!(*answers.borrow(), ["Scale"]);
}

#[gpui_kit::test]
async fn a_stall_makes_no_key_known_enter(cx: &mut TestAppContext) {
    a_stall_makes_no_key_known(cx, "enter").await;
}

#[gpui_kit::test]
async fn a_stall_makes_no_key_known_space(cx: &mut TestAppContext) {
    a_stall_makes_no_key_known(cx, "space").await;
}

/// covers #1404: a confirmation that opened behind another application, or was left for one, is
/// read only once its window is in front again: two quick presses right after the switch confirm
/// nothing, and one does half a second later.
async fn a_dialog_settles_only_in_front(cx: &mut TestAppContext, key: &'static str) {
    let window = window(cx);
    let answers: Rc<RefCell<Vec<&'static str>>> = Rc::default();
    for opened_behind in [true, false] {
        if opened_behind {
            switch_away(cx, window);
        }
        open_write(cx, window, "Scale", false, &answers);
        settle(cx, window);
        if !opened_behind {
            switch_away(cx, window);
            settle(cx, window);
        }
        switch_back(cx, window);
        for _ in 0..2 {
            down(cx, window, key, false);
            up(cx, window, key);
            pass(cx, window, 100);
        }
        let case = format!("opened behind {opened_behind}");
        assert!(answers.borrow().is_empty() && is_open(cx, window), "{case}");
        pass(cx, window, 1_500);
        down(cx, window, key, false);
        up(cx, window, key);
        assert_eq!(answers.take(), ["Scale"], "{case}");
    }
}

#[gpui_kit::test]
async fn a_dialog_settles_only_in_front_enter(cx: &mut TestAppContext) {
    a_dialog_settles_only_in_front(cx, "enter").await;
}

#[gpui_kit::test]
async fn a_dialog_settles_only_in_front_space(cx: &mut TestAppContext) {
    a_dialog_settles_only_in_front(cx, "space").await;
}

/// covers #1404: a press that began with a modifier asks for no answer, nor do its repeats and its
/// release once the modifier is let go.
async fn a_press_with_a_modifier_confirms_nothing(
    cx: &mut TestAppContext,
    key: &'static str,
    shifted: &'static str,
) {
    let window = window(cx);
    let answers: Rc<RefCell<Vec<&'static str>>> = Rc::default();
    open_write(cx, window, "Scale", false, &answers);
    settle(cx, window);
    down(cx, window, shifted, false);
    for _ in 0..3 {
        down(cx, window, key, false);
    }
    up(cx, window, key);
    assert!(answers.borrow().is_empty() && is_open(cx, window));
    down(cx, window, key, false);
    up(cx, window, key);
    assert_eq!(*answers.borrow(), ["Scale"]);
}

#[gpui_kit::test]
async fn a_press_with_a_modifier_confirms_nothing_enter(cx: &mut TestAppContext) {
    a_press_with_a_modifier_confirms_nothing(cx, "enter", "shift-enter").await;
}

#[gpui_kit::test]
async fn a_press_with_a_modifier_confirms_nothing_space(cx: &mut TestAppContext) {
    a_press_with_a_modifier_confirms_nothing(cx, "space", "shift-space").await;
}
