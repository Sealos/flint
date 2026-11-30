//! Inline validation in the YAML editor (UP-50): as the text changes, its syntax errors and what
//! the cluster's OpenAPI v3 schema finds are underlined, with the message on hover and the first
//! one under the bar.
//!
//! It is advisory and only reads (the schema, once per edit, through the view's own handle). It
//! never blocks Review: the server's dry run decides, behind the write gate as before.

use std::sync::Arc;
use std::time::Duration;

use flint_core::yaml_check::{self, Problem, Severity};
use flint_core::yaml_schema::ObjectSchemas;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::base::input::{Diagnostic, DiagnosticSeverity};
use gpui_kit::component::Theme;
use gpui_kit::component::input::{EditorState, InputEdit, InputEditsEvent, Position, Rope};
use gpui_kit::*;

use super::DetailView;
use super::edit::Phase;

/// How long typing pauses before the text is checked: a burst of keys is checked once.
pub(super) const DEBOUNCE: Duration = Duration::from_millis(250);

/// The edit's checks: the schema of its kind, once read, and what the last check found.
pub(super) struct EditCheck {
    schemas: Option<Arc<ObjectSchemas>>,
    pub problems: Vec<Problem>,
    _fetch: Task<()>,
    /// The check waiting or running; replacing it drops the one before.
    _run: Task<()>,
    /// A check is waiting or running and its problems are not shown yet.
    pub pending: bool,
    _changes: Subscription,
}

impl DetailView {
    /// Starts checking `editor`'s text, and reads the schema of `api_version` to check it with.
    pub(super) fn start_edit_check(
        &mut self,
        editor: &Entity<EditorState>,
        api_version: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> EditCheck {
        let changes = cx.subscribe_in(editor, window, |view, _, event: &InputEditsEvent, _, cx| {
            view.edit_changed(event.edits(), cx);
        });
        let fetch = match api_version {
            Some(api_version) => {
                let read = self
                    .write_core()
                    .fetch_schemas(&self.object.cluster, &api_version);
                cx.spawn(async move |view, cx| {
                    let schemas = match read.await {
                        Ok(schemas) => schemas,
                        // Only the syntax is checked; Review still asks the server.
                        Err(why) => {
                            tracing::debug!("no schema for the YAML editor: {why}");
                            return;
                        }
                    };
                    let _ = view.update(cx, |view, cx| {
                        if let Some(edit) = &mut view.edit {
                            edit.check.schemas = Some(schemas);
                            view.recheck_edit(cx);
                        }
                    });
                })
            }
            None => Task::ready(()),
        };
        EditCheck {
            schemas: None,
            problems: Vec::new(),
            _fetch: fetch,
            _run: Task::ready(()),
            pending: false,
            _changes: changes,
        }
    }

    /// The text changed by `edits`: the problems still known move with their lines, those on an
    /// edited line are dropped, and the text is checked again once typing pauses.
    pub(super) fn edit_changed(&mut self, edits: &[(InputEdit, Rope)], cx: &mut Context<Self>) {
        let Some(edit) = &mut self.edit else {
            return;
        };
        let mut problems = std::mem::take(&mut edit.check.problems);
        for (change, _) in edits {
            shift(&mut problems, change);
        }
        // The editor cleared its underlines on the edit: the ones still in place are put back.
        self.show_edit_problems(problems, cx);
        self.schedule_edit_check(DEBOUNCE, cx);
    }

    /// Checks the edit's text off the UI thread now. A check still waiting or running is dropped.
    pub(super) fn recheck_edit(&mut self, cx: &mut Context<Self>) {
        self.schedule_edit_check(Duration::ZERO, cx);
    }

    /// Checks the edit's text off the UI thread after `delay`, replacing (and so dropping) the
    /// check before: only the text as it stands when the delay ends is read and parsed.
    fn schedule_edit_check(&mut self, delay: Duration, cx: &mut Context<Self>) {
        let Some(edit) = &mut self.edit else {
            return;
        };
        edit.check.pending = true;
        edit.check._run = cx.spawn(async move |view, cx| {
            if !delay.is_zero() {
                cx.background_executor().timer(delay).await;
            }
            // The rope is shared, not copied: the string is made off the UI thread.
            let Ok(Some((text, schemas))) = view.update(cx, |view, cx| {
                view.edit.as_ref().map(|edit| {
                    (
                        edit.editor.read(cx).text().clone(),
                        edit.check.schemas.clone(),
                    )
                })
            }) else {
                return;
            };
            // On a thread and stack of its own: deep nesting recurses past a pool thread's stack.
            let checked = text.clone();
            let problems =
                yaml_check::check_on_own_thread(move || checked.to_string(), schemas).await;
            let _ = view.update(cx, |view, cx| view.edit_checked(&text, problems, cx));
        });
    }

    fn edit_checked(&mut self, text: &Rope, problems: Vec<Problem>, cx: &mut Context<Self>) {
        let Some(edit) = &mut self.edit else {
            return;
        };
        // Changed since: a newer check is on its way.
        if edit.editor.read(cx).text() != text {
            return;
        }
        edit.check.pending = false;
        self.show_edit_problems(problems, cx);
    }

    /// Underlines `problems` in the editor and keeps them for the bar.
    fn show_edit_problems(&mut self, problems: Vec<Problem>, cx: &mut Context<Self>) {
        let Some(edit) = &mut self.edit else {
            return;
        };
        edit.editor.update(cx, |state, cx| {
            if let Some(set) = state.diagnostics_mut() {
                set.clear();
                set.extend(problems.iter().map(diagnostic));
            }
            cx.notify();
        });
        edit.check.problems = problems;
        cx.notify();
    }

    /// The first problem and how many more, while the editor is on show.
    pub(super) fn edit_problems_text(&self) -> Option<(String, Severity)> {
        let edit = self.edit.as_ref()?;
        if !matches!(edit.phase, Phase::Editing | Phase::Conflict) {
            return None;
        }
        summary(&edit.check.problems)
    }

    pub(super) fn render_edit_problems(&self, theme: &Theme) -> Option<AnyElement> {
        let (text, severity) = self.edit_problems_text()?;
        let color = match severity {
            Severity::Error => theme.danger,
            Severity::Warning => theme.warning,
        };
        Some(
            div()
                .id("yaml-edit-problems")
                .test_support()
                .flex_none()
                .px_3()
                .py_1()
                .border_b_1()
                .border_color(color)
                .text_xs()
                .text_color(theme.foreground)
                .child(text)
                .into_any_element(),
        )
    }
}

/// `problems` after `edit`: those below it move by the lines it added or took away, those on a
/// line it touched are dropped until the next check.
fn shift(problems: &mut Vec<Problem>, edit: &InputEdit) {
    let first = edit.start_position.row;
    let last = edit.old_end_position.row;
    problems.retain_mut(|problem| {
        let line = problem.line as usize;
        if line < first {
            return true;
        }
        if line <= last {
            return false;
        }
        match u32::try_from(line - last + edit.new_end_position.row) {
            Ok(line) => {
                problem.line = line;
                true
            }
            Err(_) => false,
        }
    });
}

/// "Line 7: … (2 more)", errors before warnings.
fn summary(problems: &[Problem]) -> Option<(String, Severity)> {
    let first = problems
        .iter()
        .find(|p| p.severity == Severity::Error)
        .or_else(|| problems.first())?;
    let mut text = format!("Line {}: {}", first.line + 1, first.message);
    if problems.len() > 1 {
        text.push_str(&format!(" ({} more)", problems.len() - 1));
    }
    if first.severity == Severity::Warning {
        text.push_str(". Review still asks the cluster, which decides.");
    }
    Some((text, first.severity))
}

fn diagnostic(problem: &Problem) -> Diagnostic {
    let severity = match problem.severity {
        Severity::Error => DiagnosticSeverity::Error,
        Severity::Warning => DiagnosticSeverity::Warning,
    };
    Diagnostic::new(
        Position::new(problem.line, problem.start)..Position::new(problem.line, problem.end),
        problem.message.clone(),
    )
    .with_severity(severity)
}

#[cfg(test)]
#[path = "detail_edit_check_tests.rs"]
mod tests;
