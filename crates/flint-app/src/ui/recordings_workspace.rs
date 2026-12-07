//! Hosts the Recordings screen (ADR-0018, UP-112) in the main area: Show Recordings and Open
//! Recording open it over whatever the main area showed, with or without an active cluster, and
//! going anywhere else (a cluster, a kind, Home, an alert) closes it. The screen reads only the
//! local store.

// module-tests: recordings_tests.rs

use flint_core::recordings::RecordingId;
use gpui_kit::*;

use super::super::focus::release_unfocused_input;
use super::super::recordings::RecordingsView;
use super::super::registry::{
    ActivateRecordingItem, BackToRecordings, Bind, CloseRecordings, Forward, Guards, OnView,
    OpenRecording, RefreshRecordings, SelectNextRecordingItem, SelectPreviousRecordingItem,
    ShowRecordingEvent, ShowRecordings,
};
use super::Workspace;

impl Workspace {
    /// When the screen's actions are enabled: the screen is open; an event, with a timeline.
    pub(super) fn recordings_guards(guards: Guards<Self>) -> Guards<Self> {
        fn open(ws: &Workspace, _: &App) -> bool {
            ws.recordings.is_some()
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
    }

    /// The workspace's own Recordings actions: opening and closing the screen.
    pub(in crate::ui) fn bind_recordings_actions<B: Bind<Self>>(bind: B) -> B {
        bind.bind::<ShowRecordings>(|ws, _, window, cx| ws.show_recordings(None, window, cx))
            .bind::<OpenRecording>(|ws, action, window, cx| {
                ws.show_recordings(Some(RecordingId(action.id)), window, cx)
            })
            .bind::<CloseRecordings>(|ws, _, window, cx| {
                ws.close_recordings(cx);
                window.focus(&ws.focus, cx);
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

    /// Shows the screen, and opens recording `open` on it when given.
    pub(in crate::ui) fn show_recordings(
        &mut self,
        open: Option<RecordingId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Even over Home: it comes to the front, and a click still opening a problem elsewhere
        // no longer does.
        self.navigated(cx);
        self.leave_home();
        let view = match &self.recordings {
            Some(view) => view.clone(),
            None => {
                let core = self.model.read(cx).core().clone();
                let view = cx.new(|cx| RecordingsView::new(core, cx));
                self.recordings = Some(view.clone());
                view
            }
        };
        if let Some(id) = open {
            view.update(cx, |view, cx| view.open(id, cx));
        }
        let focus = view.read(cx).focus_handle();
        window.focus(&focus, cx);
        release_unfocused_input(window, cx);
        self.nav
            .update(cx, |nav, cx| nav.set_recordings_open(true, cx));
        cx.notify();
    }

    /// Closes the screen, when it is open, dropping its reads.
    pub(in crate::ui) fn close_recordings(&mut self, cx: &mut Context<Self>) {
        if self.recordings.take().is_some() {
            self.nav
                .update(cx, |nav, cx| nav.set_recordings_open(false, cx));
            cx.notify();
        }
    }

    /// The open screen.
    #[cfg(test)]
    pub(in crate::ui) fn recordings_view(&self) -> Option<Entity<RecordingsView>> {
        self.recordings.clone()
    }

    /// The screen, drawn over the main area while it is open.
    pub(super) fn render_recordings(&self) -> Option<AnyElement> {
        let view = self.recordings.clone()?;
        Some(
            div()
                .id("recordings-main")
                .flex_1()
                .min_w_0()
                .min_h_0()
                .size_full()
                .child(view)
                .into_any_element(),
        )
    }
}
