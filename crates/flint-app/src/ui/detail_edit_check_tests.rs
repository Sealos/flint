use std::sync::Arc;
use std::time::Duration;

use flint_core::yaml_check::{Problem, Severity};
use flint_core::yaml_schema::ObjectSchemas;
use flint_core::{KindId, ObjectDetail, SyncState};
use gpui_kit::base::input::FoldRange;
use gpui_kit::component::input::{InputEdit, Point};
use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};
use gpui_kit::{AppContext as _, Entity, Modifiers, TestAppContext, VisualTestContext, point, px};
use serde_json::{Value, json};

use super::{
    DEBOUNCE, KIND_UNKNOWN, KIND_UNTYPED, NOT_PARSED, OTHER_KIND, SCHEMA_READING, SCHEMA_UNREAD,
    SchemaRead, TEXT_REFUSED, shift, summary,
};
use crate::ui::detail::{DetailView, Fetch};
use crate::ui::support_tests::{TestWorkspace, WAIT, objects, open_workspace, standard_sections};

fn problem(line: u32, severity: Severity, message: &str) -> Problem {
    Problem {
        line,
        start: 0,
        end: 1,
        severity,
        message: message.to_owned(),
    }
}

// covers UP-50: the bar names the first problem, errors first, and how many more there are.
#[test]
fn the_summary_puts_errors_first_and_counts_the_rest() {
    assert_eq!(summary(&[], 0), None);
    let warning = problem(2, Severity::Warning, "\"spec.replicas\" must be an integer");
    let error = problem(5, Severity::Error, "did not find expected key");
    assert_eq!(
        summary(&[warning.clone(), error.clone()], 0),
        Some((
            "Line 6: did not find expected key (1 of 2)".to_owned(),
            Severity::Error
        ))
    );
    let (second, severity) = summary(&[warning.clone(), error], 1).unwrap();
    assert_eq!(severity, Severity::Warning);
    assert!(second.contains("(2 of 2)"), "{second}");
    let (text, severity) = summary(&[warning], 0).unwrap();
    assert_eq!(severity, Severity::Warning);
    assert!(
        text.starts_with("Line 3: \"spec.replicas\" must be an integer."),
        "{text}"
    );
    assert!(text.contains("Review still asks the cluster"), "{text}");
}

/// A schema for the Secret the tests edit: `immutable` is a boolean, `data` holds strings.
fn secret_schemas() -> Arc<ObjectSchemas> {
    Arc::new(ObjectSchemas::new(json!({"components": {"schemas": {
        "io.k8s.api.core.v1.Secret": {
            "type": "object",
            "x-kubernetes-group-version-kind": [{"group": "", "version": "v1", "kind": "Secret"}],
            "properties": {
                "apiVersion": {"type": "string"},
                "kind": {"type": "string"},
                "metadata": {"type": "object"},
                "immutable": {"type": "boolean"},
                "data": {"type": "object", "additionalProperties": {"type": "string"}},
            },
        },
    }}})))
}

/// Opens Secret `demo/conf` in the detail pane, its fetch answered by hand, and starts an
/// edit of it.
async fn edit_secret(cx: &mut TestAppContext, t: &TestWorkspace) -> Entity<DetailView> {
    let kind = KindId::new("", "secrets");
    t.connect_alpha(cx, standard_sections()).await;
    t.open_kind(
        cx,
        kind.plural(),
        objects(kind.clone(), &[("demo", "conf", 0)], SyncState::Synced, 1),
    )
    .await;
    t.dispatch(
        cx,
        "resource_list::SelectRow",
        json!({"namespace": "demo", "name": "conf"}),
    )
    .unwrap();
    let view = t.detail(cx).expect("the detail pane is open");
    let failed = view.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        matches!(&failed.read(cx).fetch, Fetch::Failed(_))
    })
    .await;
    let object = json!({
        "apiVersion": "v1",
        "kind": "Secret",
        "metadata": {"name": "conf", "namespace": "demo", "uid": "uid-conf", "resourceVersion": "1"},
        "data": {"key": "dmFsdWU="},
    });
    let detail = ObjectDetail {
        yaml: serde_saphyr::to_string(&object).unwrap(),
        object,
        managed_fields: None,
        events: Vec::new(),
        events_truncated: false,
        events_error: None,
    };
    cx.update_window(t.window, |_, window, cx| {
        view.update(cx, |v, cx| {
            v.show_fetched(detail, window, cx);
            v.start_edit(window, cx);
        })
    })
    .unwrap();
    cx.run_until_parked();
    view
}

async fn replace(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    view: &Entity<DetailView>,
    from: &str,
    to: &str,
) {
    cx.update_window(t.window, |_, window, cx| {
        view.update(cx, |v, cx| v.replace_in_edit(from, to, window, cx))
    })
    .unwrap();
    checked_now(cx, t, view).await;
}

/// Waits for the read of the edit's cluster, which is not there, to fail.
async fn read_settled(cx: &mut TestAppContext, t: &TestWorkspace, view: &Entity<DetailView>) {
    let waiting = view.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        let edit = waiting.read(cx).edit.as_ref();
        edit.is_some_and(|edit| !matches!(edit.check.schema, SchemaRead::Reading))
    })
    .await;
    checked_now(cx, t, view).await;
}

/// Hands the edit `schema` as its read would, and waits for the check with it.
async fn give_schema(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    view: &Entity<DetailView>,
    schema: Arc<ObjectSchemas>,
) {
    read_settled(cx, t, view).await;
    view.update(cx, |v, cx| {
        v.edit.as_mut().unwrap().check.schema_read(Ok(schema));
        v.recheck_edit(cx);
    });
    checked_now(cx, t, view).await;
}

/// Waits for the edit's check to land: it runs on a thread of its own.
async fn checked_now(cx: &mut TestAppContext, t: &TestWorkspace, view: &Entity<DetailView>) {
    let waiting = view.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        waiting
            .read(cx)
            .edit
            .as_ref()
            .is_some_and(|edit| !edit.check.pending)
    })
    .await;
}

/// The edit's problems, and how many the editor underlines.
fn checked(cx: &mut TestAppContext, view: &Entity<DetailView>) -> (Vec<Problem>, usize) {
    view.read_with(cx, |v, cx| {
        let edit = v.edit.as_ref().expect("an edit is open");
        let underlined = edit
            .editor
            .read(cx)
            .diagnostics()
            .map_or(0, |set| set.len());
        (edit.check.problems.clone(), underlined)
    })
}

// covers UP-50: a syntax error is underlined at its line, and clears once fixed.
#[gpui_kit::test]
async fn a_syntax_error_is_underlined_and_clears(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = edit_secret(cx, &t).await;
    assert_eq!(checked(cx, &view), (Vec::new(), 0));

    replace(cx, &t, &view, "kind: Secret", "kind: [Secret").await;
    let (problems, underlined) = checked(cx, &view);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(problems[0].severity, Severity::Error);
    assert_eq!(underlined, 1);
    let state = view.read_with(cx, |v, _| v.view_state());
    assert_eq!(state.edit_problems.len(), 1);
    assert_eq!(state.edit_problems[0].severity, "error");
    // Advisory: Review is not held back by it.
    view.read_with(cx, |v, _| assert!(v.can_review_edit()));

    replace(cx, &t, &view, "kind: [Secret", "kind: Secret").await;
    assert_eq!(checked(cx, &view), (Vec::new(), 0));
}

// covers UP-50: with the cluster's schema, a wrong type is underlined on its value and named
// without the value.
#[gpui_kit::test]
async fn a_wrong_type_is_underlined_with_the_schema(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = edit_secret(cx, &t).await;
    give_schema(cx, &t, &view, secret_schemas()).await;
    assert_eq!(checked(cx, &view), (Vec::new(), 0));

    replace(
        cx,
        &t,
        &view,
        "kind: Secret",
        "immutable: maybe\nkind: Secret",
    )
    .await;
    let (problems, underlined) = checked(cx, &view);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(problems[0].severity, Severity::Warning);
    assert_eq!(
        problems[0].message,
        "\"immutable\" must be true or false, not a string"
    );
    assert_eq!(underlined, 1);
    let text = view.read_with(cx, |v, _| v.edit_problems_text());
    assert!(text.is_some_and(|(t, _)| t.contains("\"immutable\"")));
    view.read_with(cx, |v, _| assert!(v.can_review_edit()));
}

// covers UP-50: typing is checked once it pauses, and each key restarts the wait, so a burst of
// keys is read and parsed once.
#[gpui_kit::test]
async fn typing_is_checked_once_it_pauses(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = edit_secret(cx, &t).await;
    checked_now(cx, &t, &view).await;
    let typed = |cx: &mut TestAppContext| {
        cx.update_window(t.window, |_, window, cx| {
            view.update(cx, |v, cx| {
                let edit = v.edit.as_ref().unwrap();
                let text = edit
                    .editor
                    .read(cx)
                    .value()
                    .replace("kind: Secret", "kind: [Secret");
                edit.editor
                    .update(cx, |state, cx| state.set_value(text, window, cx));
                // As a key press reports it.
                v.edit_changed(&[], cx);
            })
        })
        .unwrap();
        cx.run_until_parked();
    };
    typed(cx);
    cx.executor()
        .advance_clock(DEBOUNCE - Duration::from_millis(50));
    cx.run_until_parked();
    // Another key within the wait: it starts again.
    typed(cx);
    cx.executor()
        .advance_clock(DEBOUNCE - Duration::from_millis(50));
    cx.run_until_parked();
    view.read_with(cx, |v, _| {
        let check = &v.edit.as_ref().unwrap().check;
        assert!(check.pending);
        assert!(check.problems.is_empty(), "{:?}", check.problems);
    });
    cx.executor().advance_clock(Duration::from_millis(50));
    checked_now(cx, &t, &view).await;
    let (problems, underlined) = checked(cx, &view);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(underlined, 1);
}

fn edit(start: usize, old_end: usize, new_end: usize) -> InputEdit {
    let at = |row| Point { row, column: 0 };
    InputEdit {
        start_byte: 0,
        old_end_byte: 0,
        new_end_byte: 0,
        start_position: at(start),
        old_end_position: at(old_end),
        new_end_position: at(new_end),
    }
}

// covers UP-50: until the recheck lands, an edit moves the problems below it with their lines
// and drops those on a line it touched, so no underline is left on the wrong line.
#[test]
fn an_edit_moves_the_problems_below_it() {
    let problems = || {
        vec![
            problem(1, Severity::Warning, "above"),
            problem(4, Severity::Warning, "edited"),
            problem(9, Severity::Error, "below"),
        ]
    };
    let lines = |problems: &[Problem]| problems.iter().map(|p| p.line).collect::<Vec<_>>();

    // Two lines typed in on line 4.
    let mut moved = problems();
    shift(&mut moved, &edit(4, 4, 6));
    assert_eq!(lines(&moved), vec![1, 11]);
    // Lines 3 to 5 joined into one.
    let mut moved = problems();
    shift(&mut moved, &edit(3, 5, 3));
    assert_eq!(lines(&moved), vec![1, 7]);
    // A key on line 4 alone.
    let mut moved = problems();
    shift(&mut moved, &edit(4, 4, 4));
    assert_eq!(lines(&moved), vec![1, 9]);
}

/// The bar's text and the 1-based line the editor's cursor is on.
fn bar_and_line(cx: &mut TestAppContext, view: &Entity<DetailView>) -> (String, u32) {
    view.read_with(cx, |v, cx| {
        let edit = v.edit.as_ref().expect("an edit is open");
        let line = edit.editor.read(cx).cursor_position().line + 1;
        (v.edit_problems_text().expect("a problem").0, line)
    })
}

// covers UP-50: the bar says Warning in words, takes the cursor to the line, and Next and
// Previous step through several problems, from the bar and from the palette.
#[gpui_kit::test]
async fn the_bar_leads_to_each_problem(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = edit_secret(cx, &t).await;
    give_schema(cx, &t, &view, secret_schemas()).await;
    // Nothing to go to yet.
    assert!(
        t.dispatch(cx, "detail::GoToYamlProblem", Value::Null)
            .is_err()
    );
    replace(
        cx,
        &t,
        &view,
        "kind: Secret",
        "immutable: maybe\nkind: Secret",
    )
    .await;
    // One problem: no stepping.
    assert!(
        t.dispatch(cx, "detail::NextYamlProblem", Value::Null)
            .is_err()
    );
    replace(
        cx,
        &t,
        &view,
        "immutable: maybe",
        "bogus: 1\nimmutable: maybe",
    )
    .await;
    let (problems, _) = checked(cx, &view);
    let lines: Vec<u32> = problems.iter().map(|p| p.line + 1).collect();
    assert_eq!(lines.len(), 2, "{problems:?}");
    let (text, line) = bar_and_line(cx, &view);
    assert!(text.starts_with("Warning · Line "), "{text}");
    assert!(text.contains("(1 of 2)"), "{text}");
    assert_ne!(line, lines[0]);

    t.click(cx, "yaml-edit-problem");
    assert_eq!(bar_and_line(cx, &view).1, lines[0]);

    t.click(cx, "yaml-edit-problem-next");
    let (text, line) = bar_and_line(cx, &view);
    assert!(text.contains("(2 of 2)"), "{text}");
    assert_eq!(line, lines[1]);

    // Past the last it starts over.
    t.dispatch(cx, "detail::NextYamlProblem", Value::Null)
        .unwrap();
    cx.run_until_parked();
    assert_eq!(bar_and_line(cx, &view).1, lines[0]);
    t.dispatch(cx, "detail::PreviousYamlProblem", Value::Null)
        .unwrap();
    cx.run_until_parked();
    assert_eq!(bar_and_line(cx, &view).1, lines[1]);
}

/// The edit bar's note that only the syntax is checked, as it is drawn.
fn note(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    view: &Entity<DetailView>,
) -> Option<&'static str> {
    let note = view.read_with(cx, |v, _| {
        let check = &v.edit.as_ref().unwrap().check;
        check.syntax_only().map(|(note, why)| {
            assert!(!why.is_empty());
            note
        })
    });
    let drawn = t.find(cx, "yaml-edit-syntax-only").is_some();
    assert_eq!(drawn, note.is_some());
    note
}

/// A Secret schema whose entry says nothing about the kind's fields.
fn untyped_schemas() -> Arc<ObjectSchemas> {
    Arc::new(ObjectSchemas::new(json!({"components": {"schemas": {"w": {
        "type": "object",
        "x-kubernetes-preserve-unknown-fields": true,
        "x-kubernetes-group-version-kind": [{"group": "", "version": "v1", "kind": "Secret"}],
    }}}})))
}

// covers UP-50: the edit bar says whenever fields are not checked, and why.
#[gpui_kit::test]
async fn the_edit_bar_says_when_only_the_syntax_is_checked(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = edit_secret(cx, &t).await;
    read_settled(cx, &t, &view).await;
    assert_eq!(note(cx, &t, &view), Some(SCHEMA_UNREAD));
    view.update(cx, |v, cx| {
        v.edit.as_mut().unwrap().check.schema = SchemaRead::Reading;
        cx.notify();
    });
    assert_eq!(note(cx, &t, &view), Some(SCHEMA_READING));

    view.update(cx, |v, cx| {
        v.edit
            .as_mut()
            .unwrap()
            .check
            .schema_read(Ok(secret_schemas()));
        v.recheck_edit(cx);
    });
    // Read and not yet checked with: still not claimed.
    assert_eq!(note(cx, &t, &view), Some(SCHEMA_READING));
    checked_now(cx, &t, &view).await;
    assert_eq!(note(cx, &t, &view), None);
    for (from, to, expected) in [
        ("kind: Secret", "kind: [Secret", NOT_PARSED),
        ("kind: [Secret", "kind: Secret\nkind: Secret", TEXT_REFUSED),
        ("kind: Secret\nkind: Secret", "kind: ConfigMap", OTHER_KIND),
    ] {
        replace(cx, &t, &view, from, to).await;
        assert_eq!(note(cx, &t, &view), Some(expected), "{to}");
    }
    replace(cx, &t, &view, "kind: ConfigMap", "kind: Secret").await;
    assert_eq!(note(cx, &t, &view), None);

    give_schema(cx, &t, &view, untyped_schemas()).await;
    assert_eq!(note(cx, &t, &view), Some(KIND_UNTYPED));
    give_schema(cx, &t, &view, Arc::new(ObjectSchemas::new(json!({})))).await;
    assert_eq!(note(cx, &t, &view), Some(KIND_UNKNOWN));
}

/// Two fields the Secret schema refuses, and the bar stepped to the second.
async fn at_the_second_problem(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    view: &Entity<DetailView>,
) {
    give_schema(cx, t, view, secret_schemas()).await;
    let fields = "bogus: 1\nimmutable: maybe\nkind: Secret";
    replace(cx, t, view, "kind: Secret", fields).await;
    t.dispatch(cx, "detail::NextYamlProblem", Value::Null)
        .unwrap();
    cx.run_until_parked();
    assert!(bar_and_line(cx, view).0.contains("(2 of 2)"));
}

// covers UP-50: a check that finds fewer problems than the bar's place names the first.
#[gpui_kit::test]
async fn the_bar_stays_when_fewer_problems_come_back(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = edit_secret(cx, &t).await;
    at_the_second_problem(cx, &t, &view).await;
    // The same text against a schema that takes `bogus`: one problem comes back.
    let mut document = json!({"components": {"schemas": {"s": {
        "type": "object",
        "x-kubernetes-group-version-kind": [{"group": "", "version": "v1", "kind": "Secret"}],
        "properties": {"immutable": {"type": "boolean"}},
    }}}});
    document["components"]["schemas"]["s"]["x-kubernetes-preserve-unknown-fields"] = json!(true);
    give_schema(cx, &t, &view, Arc::new(ObjectSchemas::new(document))).await;
    assert_eq!(checked(cx, &view).0.len(), 1);
    let text = view.read_with(cx, |v, _| v.edit_problems_text());
    assert!(text.is_some_and(|(t, _)| t.contains("\"immutable\"")));
}

// covers UP-50: the line of a problem inside a folded block is opened and gets the cursor.
#[gpui_kit::test]
async fn a_problem_in_a_folded_block_is_reached(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = edit_secret(cx, &t).await;
    give_schema(cx, &t, &view, secret_schemas()).await;
    // A value under `data` that is no string, with a line on each side of it. A Secret's own
    // values are masked in the editor, so the lines go in under `data` itself.
    replace(cx, &t, &view, "data:", "data:\n  first: eA==\n  bad: 7").await;
    let (problems, _) = checked(cx, &view);
    assert_eq!(problems.len(), 1, "{problems:?}");
    let line = problems[0].line as usize;
    let editor = view.read_with(cx, |v, _| v.edit.as_ref().unwrap().editor.clone());
    let text = editor.read_with(cx, |e, _| e.value().to_string());
    let start = text.lines().position(|l| l == "data:").expect("data");
    let offset: usize = text.lines().take(start).map(|l| l.len() + 1).sum();
    editor.update(cx, |state, cx| {
        let end = text.lines().count() - 1;
        state.apply_highlighter_fold_candidates(vec![FoldRange::new(start, end.max(line + 1))], cx);
    });
    // The fold's chevron sits in the gutter, left of the text.
    let chevron = cx
        .update_window(t.window, |_, window, cx| {
            window.render_frame(cx);
            let row = editor.read(cx).range_to_bounds(&(offset..offset))?;
            Some(point(row.left() - px(15.), row.center().y))
        })
        .unwrap()
        .expect("the data line is drawn");
    // The chevron is painted, and takes a click, only with the pointer over the gutter.
    VisualTestContext::from_window(t.window, cx).simulate_mouse_move(
        chevron,
        None,
        Modifiers::none(),
    );
    cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
        .unwrap();
    VisualTestContext::from_window(t.window, cx).simulate_click(chevron, Modifiers::none());
    cx.run_until_parked();
    let hidden = |cx: &mut TestAppContext| {
        editor.read_with(cx, |e, _| e.display_map().is_buffer_line_hidden(line))
    };
    assert!(hidden(cx), "the block is folded");

    t.dispatch(cx, "detail::GoToYamlProblem", Value::Null)
        .unwrap();
    cx.run_until_parked();
    assert!(!hidden(cx));
    assert_eq!(bar_and_line(cx, &view).1, problems[0].line + 1);
}

// covers UP-50: Enter on the focused bar takes the cursor to the line.
#[gpui_kit::test]
async fn enter_on_the_focused_bar_goes_to_the_line(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = edit_secret(cx, &t).await;
    at_the_second_problem(cx, &t, &view).await;
    let target = checked(cx, &view).0[1].line + 1;
    let editor = view.read_with(cx, |v, _| v.edit.as_ref().unwrap().editor.clone());
    cx.update_window(t.window, |_, window, cx| {
        editor.update(cx, |state, cx| {
            state.set_cursor_position(gpui_kit::component::input::Position::new(0, 0), window, cx)
        })
    })
    .unwrap();
    let mut focused = false;
    for _ in 0..200 {
        cx.update_window(t.window, |_, window, cx| window.focus_next(cx))
            .unwrap();
        focused = t
            .find(cx, "yaml-edit-problem")
            .is_some_and(|bar| bar.focused() == Some(true));
        if focused {
            break;
        }
    }
    assert!(focused, "the bar takes focus");
    t.press(cx, "enter");
    assert_eq!(bar_and_line(cx, &view).1, target);
}

// covers UP-50: an edit kept open across a reconnect reads the schema again: what the old one
// found is gone, and the text and the cursor stay.
#[gpui_kit::test]
async fn a_reconnect_reads_the_schema_again(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = edit_secret(cx, &t).await;
    give_schema(cx, &t, &view, secret_schemas()).await;
    replace(
        cx,
        &t,
        &view,
        "kind: Secret",
        "immutable: maybe\nkind: Secret",
    )
    .await;
    assert_eq!(checked(cx, &view).0.len(), 1);
    assert_eq!(note(cx, &t, &view), None);
    let typed = |cx: &mut TestAppContext| {
        view.read_with(cx, |v, cx| {
            let editor = v.edit.as_ref().unwrap().editor.read(cx);
            (editor.value().to_string(), editor.cursor_position())
        })
    };
    let before = typed(cx);

    // The same cluster, up again. It is not really there, so the new read fails.
    t.show_connected_alpha(cx, standard_sections());
    read_settled(cx, &t, &view).await;
    assert_eq!(checked(cx, &view), (Vec::new(), 0));
    assert_eq!(note(cx, &t, &view), Some(SCHEMA_UNREAD));
    assert_eq!(typed(cx), before);
}
