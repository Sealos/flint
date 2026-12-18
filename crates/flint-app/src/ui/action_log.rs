//! The Action Log screen (UP-166, #1311): what Flint changed on clusters from this computer,
//! newest first, with everything the log says about the selected change below the list. It reads
//! the log's file through the core, which asks no cluster anything, and reads it again as Flint
//! adds to it. Closing the screen drops the read in flight; an export goes on.

// module-tests: action_log_tests.rs

use std::io::Write as _;
use std::ops::Range;
use std::time::Duration;

use flint_core::action_log::{ActionLogRead, Entry, EntryId, export};
use flint_core::display::ClusterNames;
use flint_core::handle::CoreHandle;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, StyledExt as _, Theme, WindowExt as _,
    h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use jiff::Timestamp;
use jiff::tz::TimeZone;

use super::action_log_model::{
    Tone, action_text, cluster_text, details, entry_count, export_name, object_text, row_label,
    status, time_text,
};
use super::log_view::LogView;
use super::log_view::save::replace_file;
use super::recordings::Load;
use super::registry::{
    self, ACTION_LOG, Bind, CloseActionLog, ExportActionLog, RefreshActionLog,
    SelectActionLogEntry, SelectNextActionLogEntry, SelectPreviousActionLogEntry,
};

/// Why an export refuses the log's own files: it would replace what it reads.
const OWN_FILE: &str = "that file is the log itself. Choose another one.";
/// The least time between two readings of a log that keeps growing.
const FOLLOW_EVERY: Duration = Duration::from_millis(250);
const ROW_HEIGHT: f32 = 26.;
const DETAILS_HEIGHT: f32 = 240.;
const DETAIL_LABEL_WIDTH: f32 = 110.;

pub const TITLE: &str = "Action Log";
/// Said on the screen whatever the log holds.
pub const ABOUT: &str = "Local activity: changes this Flint sent to clusters, kept on this \
     computer. It is not a team audit log, and leaves out changes made by others or with other \
     tools.";
pub const EMPTY: &str = "Nothing changed yet. Each change Flint makes to a cluster is listed here \
     with how it ended, without its manifest or Secret values.";

pub struct ActionLogView {
    core: CoreHandle,
    names: ClusterNames,
    focus: FocusHandle,
    log: Load<ActionLogRead>,
    /// The entry the details show.
    cursor: Option<EntryId>,
    scroll: UniformListScrollHandle,
    /// Why the log shown may be behind: the last read failed.
    stale: Option<String>,
    /// How the last export ended.
    note: Option<(Tone, String)>,
    /// An export's save dialog is open, or its file is being written.
    exporting: bool,
    read: Option<Task<()>>,
    _changes: Task<()>,
}

impl ActionLogView {
    pub fn new(core: CoreHandle, names: ClusterNames, cx: &mut Context<Self>) -> Self {
        let mut changes = core.action_log_changes();
        let mut view = Self {
            core,
            names,
            focus: cx.focus_handle(),
            log: Load::Loading,
            cursor: None,
            scroll: UniformListScrollHandle::new(),
            stale: None,
            note: None,
            exporting: false,
            read: None,
            _changes: cx.spawn(async move |this, cx| {
                while changes.changed().await.is_ok() {
                    if this.update(cx, |view, cx| view.read_log(cx)).is_err() {
                        return;
                    }
                    // A fleet run adds many at once: one reading again for all of them.
                    cx.background_executor().timer(FOLLOW_EVERY).await;
                }
            }),
        };
        view.read_log(cx);
        view
    }

    pub fn set_names(&mut self, names: ClusterNames, cx: &mut Context<Self>) {
        if self.names != names {
            self.names = names;
            cx.notify();
        }
    }

    pub fn focus_handle(&self) -> FocusHandle {
        self.focus.clone()
    }

    /// The registered actions this screen handles, for its own element and the workspace.
    pub fn bind_actions<B: Bind<Self>>(bind: B) -> B {
        bind.bind::<RefreshActionLog>(|view, _, _, cx| view.read_log(cx))
            .bind::<ExportActionLog>(|view, _, window, cx| view.export(window, cx))
            .bind::<SelectActionLogEntry>(|view, action, _, cx| view.select(&action.id, cx))
            .bind::<SelectNextActionLogEntry>(|view, _, _, cx| view.step(1, cx))
            .bind::<SelectPreviousActionLogEntry>(|view, _, _, cx| view.step(-1, cx))
    }

    pub fn entries(&self) -> &[Entry] {
        match &self.log {
            Load::Ready(log) => &log.entries,
            _ => &[],
        }
    }

    /// Whether the log was read and holds something.
    pub fn has_entries(&self) -> bool {
        !self.entries().is_empty()
    }

    pub fn can_export(&self) -> bool {
        self.has_entries() && !self.exporting
    }

    pub fn selected(&self) -> Option<&Entry> {
        let cursor = self.cursor.as_ref()?;
        self.entries().iter().find(|entry| entry.id == *cursor)
    }

    /// How many entries are listed, once read, and the selected one's label.
    #[cfg(any(test, feature = "automation"))]
    pub fn state(&self) -> (Option<usize>, Option<String>) {
        let entries = matches!(self.log, Load::Ready(_)).then(|| self.entries().len());
        let selected = self
            .selected()
            .map(|entry| row_label(entry, &self.names, Timestamp::now(), &TimeZone::system()));
        (entries, selected)
    }

    fn read_log(&mut self, cx: &mut Context<Self>) {
        let read = self.core.read_action_log();
        self.read = Some(cx.spawn(async move |this, cx| {
            let result = read.await;
            let _ = this.update(cx, |view, cx| view.set_log(result, cx));
        }));
    }

    /// Takes a read of the log: the selection stays on its entry while that is there.
    pub fn set_log(&mut self, result: Result<ActionLogRead, String>, cx: &mut Context<Self>) {
        match result {
            Ok(log) => {
                self.log = Load::Ready(log);
                self.stale = None;
            }
            // The log last read stays on screen.
            Err(error) if matches!(self.log, Load::Ready(_)) => {
                self.stale = Some(format!("Not up to date: {error}"));
            }
            Err(error) => self.log = Load::Failed(error),
        }
        if self.selected().is_none() {
            self.cursor = self.entries().first().map(|entry| entry.id.clone());
        }
        cx.notify();
    }

    fn select(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(entry) = self.entries().iter().find(|e| e.id.as_str() == id) {
            self.cursor = Some(entry.id.clone());
            cx.notify();
        }
    }

    /// Moves the selection, staying on the first and last entry.
    fn step(&mut self, by: isize, cx: &mut Context<Self>) {
        let entries = self.entries();
        let Some(last) = entries.len().checked_sub(1) else {
            return;
        };
        let at = self
            .cursor
            .as_ref()
            .and_then(|cursor| entries.iter().position(|entry| entry.id == *cursor))
            .unwrap_or(0);
        let next = at.saturating_add_signed(by).min(last);
        self.cursor = Some(entries[next].id.clone());
        self.scroll.scroll_to_item(next, ScrollStrategy::Nearest);
        cx.notify();
    }

    /// Asks where to save, then writes the log as it is by then. The write finishes even if the
    /// screen closes.
    fn export(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_export() {
            return;
        }
        self.exporting = true;
        self.note = None;
        cx.notify();
        let window = window.window_handle();
        let name = export_name(Timestamp::now(), &TimeZone::system());
        let path = cx.prompt_for_new_path(&LogView::save_dir(), Some(&name));
        let core = self.core.clone();
        cx.spawn(async move |this, cx| {
            let saved = match path.await {
                Ok(Ok(Some(path))) => {
                    let read = core.read_action_log();
                    cx.background_spawn(async move {
                        if core.is_action_log_file(&path) {
                            return Err(OWN_FILE.to_owned());
                        }
                        let log = read.await?;
                        let text = export(&log.entries).map_err(|e| e.to_string())?;
                        replace_file(&path, |mut file| file.write_all(text.as_bytes()))
                            .map_err(|e| e.to_string())?;
                        Ok(Some((log.entries.len(), path)))
                    })
                    .await
                }
                Ok(Err(error)) => Err(error.to_string()),
                // Cancelled.
                _ => Ok(None),
            };
            let note = match saved {
                Ok(None) => None,
                Ok(Some((count, path))) => Some((
                    Tone::Fine,
                    format!("Saved {} to {}.", entry_count(count), path.display()),
                )),
                Err(error) => Some((
                    Tone::Failed,
                    format!("Could not export the action log: {error}"),
                )),
            };
            let shown = this.update(cx, |view, cx| {
                view.exporting = false;
                view.note = note.clone();
                cx.notify();
            });
            if let (Err(_), Some((Tone::Failed, failure))) = (shown, note) {
                // A window closed meanwhile has nowhere left to say it.
                let _ = window.update(cx, |_, window, cx| {
                    window.push_notification(Notification::error(failure), cx);
                });
            }
        })
        .detach();
    }

    fn text(id: &'static str, text: impl Into<SharedString>, color: Hsla) -> AnyElement {
        let text = text.into();
        div()
            .id(id)
            .flex_none()
            .px_3()
            .py_1()
            .text_sm()
            .text_color(color)
            .aria_label(text.clone())
            .child(text)
            .test_support()
            .into_any_element()
    }

    fn render_rows(
        &mut self,
        range: Range<usize>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let theme = cx.theme().clone();
        let zone = TimeZone::system();
        let today = Timestamp::now();
        let muted = |text: String| {
            div()
                .flex_none()
                .max_w(relative(0.35))
                .truncate()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(text)
        };
        range
            .filter_map(|ix| {
                let entry = self.entries().get(ix)?;
                let selected = self.cursor.as_ref() == Some(&entry.id);
                let (word, tone) = status(entry);
                Some(
                    h_flex()
                        .id(("action-log-row", ix))
                        .role(gpui_kit::accesskit::Role::Button)
                        .aria_label(row_label(entry, &self.names, today, &zone))
                        .h(super::text_size::at_base(ROW_HEIGHT))
                        .px_3()
                        .gap_2()
                        .text_sm()
                        .cursor_pointer()
                        .border_1()
                        .border_color(super::theme::cursor_ring(&theme, selected))
                        .when(selected, |el| el.bg(theme.list_active))
                        .when(!selected, |el| el.hover(|el| el.bg(theme.list_hover)))
                        .on_click(registry::on_click(SelectActionLogEntry {
                            id: entry.id.as_str().to_owned(),
                        }))
                        .child(
                            div()
                                .flex_none()
                                .text_xs()
                                .text_color(tone_color(tone, &theme))
                                .child(word),
                        )
                        .child(div().flex_1().min_w_0().truncate().child(format!(
                            "{} · {}",
                            action_text(&entry.action),
                            object_text(entry)
                        )))
                        .child(muted(cluster_text(entry, &self.names)))
                        .child(muted(time_text(entry, today, &zone)))
                        .test_support()
                        .into_any_element(),
                )
            })
            .collect()
    }

    fn render_list(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        match &self.log {
            Load::Loading => Self::text("action-log-loading", "Loading…", theme.muted_foreground),
            Load::Failed(error) => Self::text("action-log-error", error.clone(), theme.danger),
            Load::Ready(log) if log.entries.is_empty() => {
                Self::text("action-log-empty", EMPTY, theme.muted_foreground)
            }
            Load::Ready(log) => uniform_list(
                "action-log-rows",
                log.entries.len(),
                cx.processor(Self::render_rows),
            )
            .track_scroll(&self.scroll)
            .size_full()
            .into_any_element(),
        }
    }

    fn render_details(&self, theme: &Theme) -> Option<AnyElement> {
        let entry = self.selected()?;
        let rows = details(entry, self.entries(), &self.names, &TimeZone::system());
        Some(
            v_flex()
                .id("action-log-details")
                .flex_none()
                .max_h(super::text_size::at_base(DETAILS_HEIGHT))
                .overflow_y_scroll()
                .px_3()
                .py_2()
                .gap_1()
                .border_t_1()
                .border_color(theme.border)
                .children(rows.into_iter().map(|(label, text)| {
                    h_flex()
                        .id(label)
                        .items_start()
                        .gap_2()
                        .text_sm()
                        .aria_label(format!("{label}: {text}"))
                        .child(
                            div()
                                .flex_none()
                                .w(super::text_size::at_base(DETAIL_LABEL_WIDTH))
                                .text_color(theme.muted_foreground)
                                .child(label),
                        )
                        .child(div().flex_1().min_w_0().child(text))
                        .test_support()
                }))
                .into_any_element(),
        )
    }

    fn render_header(&self, theme: &Theme) -> AnyElement {
        let count = match &self.log {
            Load::Ready(log) => entry_count(log.entries.len()),
            _ => String::new(),
        };
        h_flex()
            .id("action-log-header")
            .flex_none()
            .px_3()
            .py_1()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .child(div().flex_none().font_semibold().child(TITLE))
            .child(
                div()
                    .id("action-log-count")
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .aria_label(count.clone())
                    .child(count)
                    .test_support(),
            )
            .child(
                Button::new("action-log-export")
                    .ghost()
                    .xsmall()
                    .label("Export…")
                    .tooltip(
                        "Save the whole log to a file, one JSON entry a line. It names clusters, \
                         servers, users and objects.",
                    )
                    .disabled(!self.can_export())
                    .on_click(registry::on_click(ExportActionLog)),
            )
            .child(
                Button::new("action-log-refresh")
                    .ghost()
                    .xsmall()
                    .label("Refresh")
                    .tooltip("Read the log again, with what another Flint added to it")
                    .on_click(registry::on_click(RefreshActionLog)),
            )
            .child(
                Button::new("action-log-close")
                    .ghost()
                    .xsmall()
                    .label("Close")
                    .on_click(registry::on_click(CloseActionLog)),
            )
            .into_any_element()
    }

    /// What the list leaves out: entries still to be saved, and lines not read.
    fn render_gaps(&self, theme: &Theme) -> Vec<AnyElement> {
        let Load::Ready(log) = &self.log else {
            return Vec::new();
        };
        let mut gaps = Vec::new();
        if log.unsaved > 0 {
            gaps.push(Self::text(
                "action-log-unsaved",
                format!(
                    "Not saved to this computer yet, so not listed: {}. Flint tries again with \
                     the next change.",
                    entry_count(log.unsaved)
                ),
                theme.warning,
            ));
        }
        if log.lost > 0 {
            gaps.push(Self::text(
                "action-log-lost",
                format!(
                    "Could not be saved, so missing from this log: {}.",
                    entry_count(log.lost)
                ),
                theme.danger,
            ));
        }
        if log.older_unread {
            gaps.push(Self::text(
                "action-log-older-unread",
                "The older part of this log could not be read, so its entries are missing.",
                theme.danger,
            ));
        }
        if log.unreadable > 0 {
            gaps.push(Self::text(
                "action-log-unreadable",
                format!(
                    "Left out, as they were cut short or are from another version of Flint: {}.",
                    entry_count(log.unreadable)
                ),
                theme.warning,
            ));
        }
        gaps
    }
}

fn tone_color(tone: Tone, theme: &Theme) -> Hsla {
    match tone {
        Tone::Fine => theme.muted_foreground,
        Tone::Warning => theme.warning,
        Tone::Failed => theme.danger,
    }
}

impl Focusable for ActionLogView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for ActionLogView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let list = self.render_list(&theme, cx);
        let element =
            v_flex()
                .id("action-log-view")
                .relative()
                .key_context(ACTION_LOG)
                .aria_label(TITLE)
                .track_focus(&self.focus)
                .size_full()
                .child(self.render_header(&theme))
                .child(Self::text(
                    "action-log-about",
                    ABOUT,
                    theme.muted_foreground,
                ))
                .children(self.render_gaps(&theme))
                .children(
                    self.stale
                        .clone()
                        .map(|why| Self::text("action-log-stale", why, theme.danger)),
                )
                .children((self.note.clone()).map(|(tone, text)| {
                    Self::text("action-log-note", text, tone_color(tone, &theme))
                }))
                .child(div().flex_1().min_h_0().child(list))
                .children(self.render_details(&theme))
                .when(self.focus.is_focused(window), |el| {
                    el.child(super::theme::pane_focus_ring(&theme))
                })
                .test_support();
        Self::bind_actions(registry::OnView::new(element, cx)).into_element()
    }
}
