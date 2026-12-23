//! Hosts the Recordings screen (ADR-0018, UP-112) in the main area. Show Recordings and Open
//! Recording close what the main area showed first (the list, the detail, the overview,
//! External Secrets, an open set), asking about an unapplied edit or an unsaved set as any
//! other move away does, so nothing of a cluster stays reachable behind the screen. The screen
//! closes once the main area shows something else: another cluster, a kind, an overview, Home
//! or a set. It reads only the local store.

// module-tests: recordings_tests.rs

use std::rc::Rc;

use flint_core::ClusterId;
use flint_core::keep_watching::KeepWatching;
use flint_core::recordings::{GapReason, RecordingId};
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, Selectable as _, Sizable as _, Theme, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::super::focus::release_unfocused_input;
use super::super::home::{OnSignIn, disabled_sign_in_button, sign_in_button};
use super::super::recordings::{RecordingsView, TITLE};
use super::super::recordings_list::entry_label;
use super::super::recordings_model::target_label;
use super::super::registry::{
    self, ActionError, ActivateRecordingItem, BackToRecordings, Bind, ClearRecordingFilters,
    CloseRecordings, DeleteRecordingById, DeleteSelectedRecording, FocusRecordingFilter, Forward,
    Guards, JumpToNewestInRecording, OnView, OpenRecording, RefreshRecordings, SelectCluster,
    SelectNextRecordingItem, SelectPreviousRecordingItem, SetRecordingFilter,
    ShowEarlierInRecording, ShowLaterInRecording, ShowRecordingEvent, ShowRecordings,
    StarRecordingById, StarSelectedRecording, ZoomInRecording, ZoomOutRecording,
};
use super::Workspace;

impl Workspace {
    /// When the screen's actions are enabled: the screen is open; an event, with a timeline.
    pub(super) fn recordings_guards(guards: Guards<Self>) -> Guards<Self> {
        fn open(ws: &Workspace, _: &App) -> bool {
            ws.recordings.is_some()
        }
        fn selected(ws: &Workspace, cx: &App) -> bool {
            ws.recordings
                .as_ref()
                .is_some_and(|view| view.read(cx).selected().is_some())
        }
        fn ended(ws: &Workspace, cx: &App) -> bool {
            ws.recordings.as_ref().is_some_and(|view| {
                view.read(cx)
                    .selected()
                    .is_some_and(|summary| !summary.running())
            })
        }
        fn timeline(ws: &Workspace, cx: &App) -> bool {
            ws.recordings
                .as_ref()
                .is_some_and(|view| view.read(cx).opened_id().is_some())
        }
        guards
            .when::<CloseRecordings>(open)
            .when::<RefreshRecordings>(open)
            .when::<BackToRecordings>(open)
            .when::<SelectNextRecordingItem>(open)
            .when::<SelectPreviousRecordingItem>(open)
            .when::<ActivateRecordingItem>(open)
            .when::<ShowRecordingEvent>(timeline)
            .when::<ZoomInRecording>(timeline)
            .when::<ZoomOutRecording>(timeline)
            .when::<ShowEarlierInRecording>(timeline)
            .when::<ShowLaterInRecording>(timeline)
            .when::<JumpToNewestInRecording>(|ws, cx| {
                timeline(ws, cx) && ws.recordings_selected_runs(cx)
            })
            .when::<FocusRecordingFilter>(|ws, cx| open(ws, cx) && !timeline(ws, cx))
            .when::<ClearRecordingFilters>(open)
            .when::<SetRecordingFilter>(open)
            .add::<StarRecordingById>(open, |ws, a, cx| {
                match ws.listed_recording(a.id, cx).is_some() {
                    true => Ok(()),
                    false => Err(ActionError::rejected::<StarRecordingById>(
                        "it is no longer listed",
                    )),
                }
            })
            .add::<DeleteRecordingById>(open, |ws, a, cx| match ws.listed_recording(a.id, cx) {
                Some(running) if !running => Ok(()),
                Some(_) => Err(ActionError::rejected::<DeleteRecordingById>(
                    "stop it before deleting it",
                )),
                None => Err(ActionError::rejected::<DeleteRecordingById>(
                    "it is no longer listed",
                )),
            })
            .when::<StarSelectedRecording>(selected)
            .when::<DeleteSelectedRecording>(ended)
    }

    /// Whether the open screen lists recording `id`, and if so whether it runs.
    pub(super) fn listed_recording(&self, id: i64, cx: &App) -> Option<bool> {
        let view = self.recordings.as_ref()?.read(cx);
        view.recording(RecordingId(id)).map(|r| r.running())
    }

    fn recordings_selected_runs(&self, cx: &App) -> bool {
        self.recordings
            .as_ref()
            .and_then(|view| view.read(cx).selected())
            .is_some_and(|summary| summary.running())
    }

    /// The workspace's own Recordings actions: opening and closing the screen.
    pub(in crate::ui) fn bind_recordings_actions<B: Bind<Self>>(bind: B) -> B {
        bind.bind::<ShowRecordings>(|ws, _, window, cx| ws.show_recordings(None, window, cx))
            .bind::<OpenRecording>(|ws, action, window, cx| {
                ws.show_recordings_at(Some(RecordingId(action.id)), action.at_ms, window, cx)
            })
            .bind::<CloseRecordings>(|ws, _, window, cx| {
                ws.close_recordings(cx);
                // Back to the active cluster's overview, as after connecting.
                ws.open_default_overview(window, cx);
                ws.recover_focus(window, cx);
            })
    }

    /// Registers the Recordings actions on the workspace's element: its own, and the open
    /// screen's, wherever focus is in the window.
    pub(super) fn register_recordings_actions<E: InteractiveElement>(
        &self,
        element: E,
        cx: &Context<Self>,
    ) -> E {
        let element = Self::bind_recordings_actions(OnView::new(element, cx)).into_element();
        RecordingsView::bind_actions(Forward::new(element, self.recordings.as_ref())).into_element()
    }

    /// Shows the screen, and opens recording `open` on it when given. What the main area showed
    /// closes first, once an unapplied edit or an unsaved set is let go.
    pub(in crate::ui) fn show_recordings(
        &mut self,
        open: Option<RecordingId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_recordings_at(open, None, window, cx);
    }

    fn show_recordings_at(
        &mut self,
        open: Option<RecordingId>,
        at_ms: Option<i64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.recordings.is_none() {
            if self.asks_before_leaving(window, cx, move |ws, window, cx| {
                ws.show_recordings_at(open, at_ms, window, cx)
            }) {
                return;
            }
            if self.asks_before_leaving_set(window, cx, move |ws, window, cx| {
                ws.show_recordings_at(open, at_ms, window, cx)
            }) {
                return;
            }
        }
        // Even over Home: it comes to the front, and a click still opening a problem elsewhere
        // no longer does.
        self.navigated(cx);
        self.leave_home();
        // Nothing of a cluster stays open behind the screen: no list or detail whose writes and
        // sessions the keys could still reach, no overview or External Secrets reading on.
        self.close_list(cx);
        self.close_action_log(cx);
        self.recordings_over = self.cluster.clone();
        let view = match &self.recordings {
            Some(view) => view.clone(),
            None => {
                let core = self.model.read(cx).core().clone();
                let names = self.cluster_names(cx);
                let view = cx.new(|cx| RecordingsView::new(core, names, cx));
                self.recordings = Some(view.clone());
                view
            }
        };
        match open {
            Some(id) => view.update(cx, |view, cx| view.open_at(id, at_ms, cx)),
            // The entry, or Show Recordings, from a timeline: back to the list.
            None => {
                view.update(cx, |view, cx| view.back(cx));
            }
        }
        let focus = view.read(cx).focus_handle();
        window.focus(&focus, cx);
        release_unfocused_input(window, cx);
        cx.notify();
    }

    /// Closes the screen, when it is open, dropping its reads.
    pub(in crate::ui) fn close_recordings(&mut self, cx: &mut Context<Self>) {
        self.recordings_over = None;
        if self.recordings.take().is_some() {
            // A recording may have been deleted on the screen.
            self.home.recordings_dirty = true;
            cx.notify();
        }
    }

    /// Closes the screen once the main area moved on: another cluster is active, or a list,
    /// a detail, an overview, External Secrets, Home or a set opened. A move that went nowhere
    /// (Go Back with no history, a refused switch) leaves it open. Called as the workspace
    /// draws.
    pub(super) fn recordings_follow_main(&mut self, cx: &mut Context<Self>) {
        if self.recordings.is_none() {
            return;
        }
        if self.main_moved_from(&self.recordings_over) {
            self.close_recordings(cx);
        }
    }

    /// Whether the main area shows something else since a screen opened over it on `cluster`.
    pub(super) fn main_moved_from(&self, cluster: &Option<ClusterId>) -> bool {
        self.cluster != *cluster
            || self.home.open
            || self.sets.is_open()
            || self.list.is_some()
            || self.detail.is_some()
            || self.dashboard.is_some()
            || self.external_secrets.is_some()
    }

    /// Whether a screen that reads only this computer (Recordings, the Action Log) stands in
    /// place of the main area's other panes.
    pub(super) fn local_screen_open(&self) -> bool {
        self.recordings.is_some() || self.action_log.is_some()
    }

    /// The open screen's focus, for the Tab order.
    pub(super) fn recordings_focus(&self, cx: &App) -> Option<FocusHandle> {
        Some(self.recordings.as_ref()?.read(cx).focus_handle())
    }

    /// The open screen.
    #[cfg(test)]
    pub(in crate::ui) fn recordings_view(&self) -> Option<Entity<RecordingsView>> {
        self.recordings.clone()
    }

    /// Shows why a Sign In Once of `cluster` was refused, as Home does.
    #[cfg(test)]
    pub(in crate::ui) fn pretend_sign_in_refused(&mut self, cluster: &str, cx: &mut Context<Self>) {
        self.home.sign_in_error = Some("refused".into());
        self.home.sign_in_asked = Some(cluster.to_owned());
        cx.notify();
    }

    /// The open recording, for the view state.
    #[cfg(any(test, feature = "automation"))]
    pub(super) fn recordings_state(&self, cx: &App) -> Option<super::super::view_state::Main> {
        let view = self.recordings.as_ref()?.read(cx);
        Some(super::super::view_state::Main::Recordings {
            recording: view.opened_id().map(|id| id.0),
            listed: view.listed_state(),
            visible_lines: view.visible_log_lines(),
            selected: view.selected().map(|summary| summary.id.0),
            notes: view.notes_state(),
            not_recorded: view.not_recorded_state(),
        })
    }

    /// The sidebar's Recordings entry, under Home: there with or without a cluster, its
    /// discovery or a set.
    pub(super) fn render_recordings_entry(&self, theme: &Theme) -> impl IntoElement {
        let running = self.running_recordings();
        let full = self.full_recordings();
        let paused = running.iter().any(|r| r.paused.is_some());
        let idle = paused || running.iter().any(|r| full.contains(&r.id));
        let label = entry_label(TITLE, running, full);
        div()
            .id("recordings-entry")
            .key_context(registry::SIDEBAR_BUTTON)
            .flex_none()
            .w_full()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(theme.sidebar_border)
            .child(
                Button::new("open-recordings")
                    .xsmall()
                    .ghost()
                    .w_full()
                    .label(label)
                    .when(idle, |el| el.text_color(theme.warning))
                    .selected(self.recordings.is_some())
                    .tooltip(if paused {
                        "Workload recordings kept on this computer, for every cluster. A paused \
                         one records nothing until its cluster is connected again."
                    } else if idle {
                        "Workload recordings kept on this computer, for every cluster. A full \
                         one is starred and at its size limit: it records nothing more."
                    } else {
                        "Workload recordings kept on this computer, for every cluster."
                    })
                    .on_click(registry::on_click(ShowRecordings)),
            )
            .test_support()
    }

    /// The screen, drawn over the main area while it is open.
    pub(super) fn render_recordings(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let view = self.recordings.clone()?;
        Some(
            v_flex()
                .id("recordings-main")
                .flex_1()
                .min_w_0()
                .min_h_0()
                .size_full()
                .children(self.render_paused_recording(cx))
                .child(div().flex_1().min_h_0().child(view))
                .into_any_element(),
        )
    }

    /// Over the screen while the selected recording waits for a sign-in: what is lost meanwhile,
    /// and its cluster's own Sign In Once as Home's card has it ([`Self::sign_in_home_card`]),
    /// with the same rules and the same consent for one run. A cluster that signs in elsewhere
    /// (the selected one, a member of the open set, one with an auth provider) offers Open, as
    /// its card does. Only for a recording this Flint runs: a sign-in here goes on with no other.
    fn render_paused_recording(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let theme = cx.theme();
        let view = self.recordings.as_ref()?.read(cx);
        let id = view.selected()?.id;
        let recording = self.running_recordings().iter().find(|r| r.id == id)?;
        if recording.paused?.reason != GapReason::SignInNeeded {
            return None;
        }
        let cluster = recording.context.clone();
        let shown = self.cluster_names(cx).exact(&cluster);
        let model = self.model.read(cx);
        let waits = model.sign_in_waits_for(&cluster).is_some();
        let selected = self.cluster.as_deref() == Some(cluster.as_str());
        // Its sign-in was agreed to: until the next check the recording is still paused.
        let agreed = !selected
            && model
                .keep_watching(&cluster)
                .is_some_and(|view| view.status == KeepWatching::Watching);
        let text = format!(
            "{} in {} is paused: nothing is recorded until {shown} is signed in to.{}",
            target_label(&recording.target),
            recording.namespace,
            if waits {
                " Its sign-in waits for another one."
            } else if agreed {
                " Once it is, the recording goes on at its next check."
            } else {
                ""
            }
        );
        // Only why this cluster's was refused: Home's last one may have been another's.
        let sign_in_error = self
            .home
            .sign_in_error
            .clone()
            .filter(|_| self.home.sign_in_asked.as_deref() == Some(cluster.as_str()));
        let button = match self.home_sign_in(&cluster, cx) {
            Some(Ok(target)) => {
                let ws = cx.entity().downgrade();
                let sign_in: OnSignIn = Rc::new(move |target, cx| {
                    let _ = ws.update(cx, |ws, cx| ws.sign_in_home_card(target, cx));
                });
                Some(sign_in_button(&target, &shown, &sign_in))
            }
            Some(Err(why)) => Some(disabled_sign_in_button(&cluster, &shown, why)),
            None if waits || agreed => None,
            None => {
                let open = Button::new("recording-open-cluster")
                    .xsmall()
                    .outline()
                    .label("Open Cluster")
                    .accessibility_label(format!("Open {shown}"))
                    .tooltip(format!("Go to {shown}, and sign in to it there."));
                // The selected cluster is behind this screen already.
                Some(if selected {
                    open.on_click(registry::on_click(CloseRecordings))
                } else {
                    open.on_click(registry::on_click(SelectCluster { cluster }))
                })
            }
        };
        Some(
            h_flex()
                .id("recording-paused")
                .flex_none()
                .flex_wrap()
                .px_3()
                .py_1()
                .gap_2()
                .text_xs()
                .text_color(theme.warning)
                .border_b_1()
                .border_color(theme.border)
                .aria_label(text.clone())
                .child(div().min_w_0().child(text))
                .children(button)
                .children(sign_in_error.map(|why| {
                    div()
                        .id("recording-sign-in-error")
                        .aria_label(why.clone())
                        .child(why)
                        .test_support()
                }))
                .test_support()
                .into_any_element(),
        )
    }
}
