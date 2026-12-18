//! Hosts the Action Log screen (UP-166) in the main area, as the Recordings screen is: opening
//! it closes what the main area showed, asking about an unapplied edit or an unsaved set first,
//! and it closes once the main area shows something else. It reads only this computer.

// module-tests: action_log_tests.rs

use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Selectable as _, Sizable as _, Theme};
use gpui_kit::*;

use super::super::action_log::{ActionLogView, TITLE};
use super::super::focus::release_unfocused_input;
use super::super::registry::{
    self, Bind, CloseActionLog, ExportActionLog, Forward, Guards, OnView, RefreshActionLog,
    SelectActionLogEntry, SelectNextActionLogEntry, SelectPreviousActionLogEntry, ShowActionLog,
};
use super::Workspace;

impl Workspace {
    /// When the screen's actions are enabled: it is open, with an entry to act on.
    pub(super) fn action_log_guards(guards: Guards<Self>) -> Guards<Self> {
        fn open(ws: &Workspace, _: &App) -> bool {
            ws.action_log.is_some()
        }
        fn listed(ws: &Workspace, cx: &App) -> bool {
            (ws.action_log.as_ref()).is_some_and(|view| view.read(cx).has_entries())
        }
        guards
            .when::<CloseActionLog>(open)
            .when::<RefreshActionLog>(open)
            .when::<ExportActionLog>(|ws, cx| {
                (ws.action_log.as_ref()).is_some_and(|view| view.read(cx).can_export())
            })
            .when::<SelectActionLogEntry>(listed)
            .when::<SelectNextActionLogEntry>(listed)
            .when::<SelectPreviousActionLogEntry>(listed)
    }

    /// The workspace's own Action Log actions: opening and closing the screen.
    pub(in crate::ui) fn bind_action_log_actions<B: Bind<Self>>(bind: B) -> B {
        bind.bind::<ShowActionLog>(|ws, _, window, cx| ws.show_action_log(window, cx))
            .bind::<CloseActionLog>(|ws, _, window, cx| ws.leave_action_log(window, cx))
    }

    /// Closes the screen, when it is open, for the active cluster's overview, as after
    /// connecting.
    pub(super) fn leave_action_log(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.action_log.is_some() {
            self.close_action_log(cx);
            self.open_default_overview(window, cx);
            // A cluster picked in the sidebar leaves focus there, so its arrows keep working.
            if !self.sidebar_focus.contains_focused(window, cx) {
                self.recover_focus(window, cx);
            }
        }
    }

    /// Registers the Action Log actions on the workspace's element: its own, and the open
    /// screen's, wherever focus is in the window.
    pub(super) fn register_action_log_actions<E: InteractiveElement>(
        &self,
        element: E,
        cx: &Context<Self>,
    ) -> E {
        let element = Self::bind_action_log_actions(OnView::new(element, cx)).into_element();
        ActionLogView::bind_actions(Forward::new(element, self.action_log.as_ref())).into_element()
    }

    /// Shows the screen. What the main area showed closes first, once an unapplied edit or an
    /// unsaved set is let go.
    fn show_action_log(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.action_log.is_none()
            && (self.asks_before_leaving(window, cx, Self::show_action_log)
                || self.asks_before_leaving_set(window, cx, Self::show_action_log))
        {
            return;
        }
        self.navigated(cx);
        self.leave_home();
        // Nothing of a cluster stays open behind the screen, as behind Recordings.
        self.close_list(cx);
        self.close_recordings(cx);
        self.action_log_over = self.cluster.clone();
        let view = match &self.action_log {
            Some(view) => view.clone(),
            None => {
                let core = self.model.read(cx).core().clone();
                let names = self.cluster_names(cx);
                let view = cx.new(|cx| ActionLogView::new(core, names, cx));
                self.action_log.insert(view).clone()
            }
        };
        let focus = view.read(cx).focus_handle();
        window.focus(&focus, cx);
        release_unfocused_input(window, cx);
        cx.notify();
    }

    /// Closes the screen, when it is open, dropping its reads.
    pub(super) fn close_action_log(&mut self, cx: &mut Context<Self>) {
        self.action_log_over = None;
        if self.action_log.take().is_some() {
            cx.notify();
        }
    }

    /// Closes the screen once the main area moved on ([`Self::main_moved_from`]). Called as the
    /// workspace draws.
    pub(super) fn action_log_follow_main(&mut self, cx: &mut Context<Self>) {
        if self.action_log.is_some() && self.main_moved_from(&self.action_log_over) {
            self.close_action_log(cx);
        }
    }

    /// The open screen's focus, for the Tab order.
    pub(super) fn action_log_focus(&self, cx: &App) -> Option<FocusHandle> {
        Some(self.action_log.as_ref()?.read(cx).focus_handle())
    }

    /// The open screen.
    #[cfg(test)]
    pub(in crate::ui) fn action_log_view(&self) -> Option<Entity<ActionLogView>> {
        self.action_log.clone()
    }

    /// The open screen, for the view state.
    #[cfg(any(test, feature = "automation"))]
    pub(super) fn action_log_state(&self, cx: &App) -> Option<super::super::view_state::Main> {
        let (entries, selected) = self.action_log.as_ref()?.read(cx).state();
        Some(super::super::view_state::Main::ActionLog { entries, selected })
    }

    /// The sidebar's Action Log entry, under Recordings: there with or without a cluster.
    pub(super) fn render_action_log_entry(&self, theme: &Theme) -> impl IntoElement {
        div()
            .id("action-log-entry")
            .key_context(registry::SIDEBAR_BUTTON)
            .flex_none()
            .w_full()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(theme.sidebar_border)
            .child(
                Button::new("open-action-log")
                    .xsmall()
                    .ghost()
                    .w_full()
                    .label(TITLE)
                    .selected(self.action_log.is_some())
                    .tooltip("What Flint changed on clusters from this computer.")
                    .on_click(registry::on_click(ShowActionLog)),
            )
            .test_support()
    }

    /// The screen, drawn over the main area while it is open.
    pub(super) fn render_action_log(&self) -> Option<AnyElement> {
        let view = self.action_log.clone()?;
        Some(
            div()
                .id("action-log-main")
                .flex_1()
                .min_w_0()
                .min_h_0()
                .size_full()
                .child(view)
                .into_any_element(),
        )
    }
}
