//! What of the list and the detail pane is on screen, and so what an action may take its target
//! from (UP-155). The question is what is drawn, never what covers it: a layout nobody thought of
//! here draws neither pane, and then no action has a target.

// module-tests: hidden_object_tests.rs

use std::marker::PhantomData;

use gpui_kit::{Action, App, Context, Entity, FocusHandle, Window};

use super::super::clusters::connection_stopped;
use super::super::detail::{DetailView, Opened, TakeFocus, refused};
use super::super::list::ResourceList;
use super::super::list::combined::CombinedResourceList;
use super::super::registry::{Bind, Handler};
use super::{MainPanes, Workspace, takes_focus};

/// Why an action on the selected object is refused while another view covers it.
const COVERED: &str = "another screen covers the detail pane";
/// Why it is refused while the main area shows neither the object nor its row.
const NOT_DRAWN: &str = "neither its row nor its details are on screen";

/// Which of the two panes the main area draws.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Drawn {
    pub list: bool,
    pub detail: bool,
    /// Whether the selection may move. Not beside an edit that stands alone because its list
    /// cannot be shown: a row chosen there would take the edit's place unseen.
    pub rows: bool,
}

impl Workspace {
    /// The panes `render_main` draws, a modal over them or not.
    pub(super) fn drawn_panes(&self, cx: &App) -> Drawn {
        if self.usage_panes_covered(cx) {
            return Drawn::default();
        }
        let beside = self.detail.is_some() && !self.detail_hidden_by_menu(cx);
        let panes = |list: bool, detail: bool| Drawn {
            list,
            detail,
            rows: true,
        };
        if self.sets.is_open() {
            return match self.set_detail_alone() {
                true => panes(false, true),
                false => panes(true, beside && !self.narrow),
            };
        }
        if self.edit_shown_alone(cx).is_some() {
            return Drawn {
                rows: false,
                ..panes(false, true)
            };
        }
        let connected = self
            .model
            .read(cx)
            .active_coverage()
            .is_some_and(|coverage| !connection_stopped(&coverage));
        if self.list.is_none() || !connected {
            return Drawn::default();
        }
        match self.main_panes(cx) {
            MainPanes::DetailAlone => panes(false, true),
            MainPanes::ListAlone => panes(true, false),
            MainPanes::Split => panes(true, beside),
        }
    }

    /// Whether another view covers the list and the detail pane: a dashboard, External Secrets,
    /// Home, the Alerts inbox, a local screen, a maximized dock, or Settings. A detail alone in a
    /// narrow window does not cover its list: it depends on the list for whether its object is
    /// gone, for stepping and for reopening a row.
    pub(in crate::ui) fn selection_covered(&self, cx: &App) -> bool {
        self.usage_panes_covered(cx) || self.settings_page.open
    }

    /// The selected object's detail pane, for an action that takes its target from it: refused,
    /// saying why, unless the object is on screen, as its details or as its row in a list. Every
    /// such action asks this, in its guard and in its handler. What is already bound to a target
    /// (an open dialog, a review) reads [`Self::detail_view`] instead.
    pub(in crate::ui) fn shown_detail(
        &self,
        cx: &App,
    ) -> Result<&Entity<DetailView>, &'static str> {
        let detail = self.detail.as_ref().ok_or("no object is selected")?;
        if self.selection_covered(cx) {
            return Err(COVERED);
        }
        let drawn = self.drawn_panes(cx);
        if drawn.detail || (drawn.list && self.lists_row_of(detail, cx)) {
            Ok(detail)
        } else {
            Err(NOT_DRAWN)
        }
    }

    /// Whether the open list has the row of `detail`'s object among those it shows.
    fn lists_row_of(&self, detail: &Entity<DetailView>, cx: &App) -> bool {
        let object = detail.read(cx).object();
        match &self.sets.running {
            Some(run) => run
                .list
                .read(cx)
                .lists_selected(&object.cluster, &object.uid),
            None => self
                .list
                .as_ref()
                .is_some_and(|list| list.read(cx).lists_selected(&object.uid)),
        }
    }

    /// Whether the selection may move: the list is on screen, or the detail that follows it.
    pub(in crate::ui) fn rows_reachable(&self, cx: &App) -> bool {
        !self.settings_page.open && self.drawn_panes(cx).rows
    }

    /// Whether Home itself is what the person sees: not the Alerts inbox or a set's dashboard in
    /// its place, nor with Settings or a maximized dock over it.
    pub(in crate::ui) fn home_in_front(&self, cx: &App) -> bool {
        self.home_shown(cx)
            && self.home.alerts.is_none()
            && self.home.dashboard.is_none()
            && !self.dock_maximized
            && !self.settings_page.open
    }

    pub(in crate::ui) fn settings_open(&self) -> bool {
        self.settings_page.open
    }

    /// The single cluster's list, while its selection may move.
    pub(super) fn reachable_list(&self, cx: &App) -> Option<&Entity<ResourceList>> {
        self.list.as_ref().filter(|_| self.rows_reachable(cx))
    }

    /// The open set's list, while its selection may move.
    pub(super) fn reachable_set_list(&self, cx: &App) -> Option<&Entity<CombinedResourceList>> {
        let run = self.sets.running.as_ref()?;
        self.rows_reachable(cx).then_some(&run.list)
    }

    fn list_drawn(&self, cx: &App) -> bool {
        !self.settings_page.open && self.drawn_panes(cx).list
    }

    /// The single cluster's list, while it is drawn: where a row's menu can open.
    pub(super) fn drawn_list(&self, cx: &App) -> Option<&Entity<ResourceList>> {
        self.list.as_ref().filter(|_| self.list_drawn(cx))
    }

    /// The open set's list, while it is drawn.
    pub(super) fn drawn_set_list(&self, cx: &App) -> Option<&Entity<CombinedResourceList>> {
        let run = self.sets.running.as_ref()?;
        self.list_drawn(cx).then_some(&run.list)
    }

    /// Whether `focus` is a problem's row on Home or on a dashboard, which has a menu of its own.
    pub(super) fn is_problem_row(&self, focus: &FocusHandle, cx: &App) -> bool {
        (self.home_shown(cx) && self.home.problems.is_row(focus))
            || self
                .set_dashboard()
                .is_some_and(|view| view.read(cx).is_problem_row(focus))
    }

    /// What the terminal-style keymap may reach: the rows, and the selected object. With no
    /// object selected its keys go to the handlers, which say so.
    pub(super) fn keys_reach(&self, cx: &App) -> super::super::keymap::Reach {
        let rows = self.rows_reachable(cx);
        super::super::keymap::Reach {
            rows,
            object: match self.detail {
                Some(_) => self.shown_detail(cx).is_ok(),
                None => rows,
            },
        }
    }

    /// Opens what a Logs or Shell waited for, unless its object left the screen while it waited:
    /// the answer may land before the next draw, where [`Self::follow_screen`] drops the wait.
    pub(super) fn open_after_wait(
        &mut self,
        opened: &Opened,
        focus: &TakeFocus,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !opened.is_bound() && self.shown_detail(cx).is_err() {
            let why = "it left the screen before it could open";
            self.refuse(refused(opened.opening(), why), cx);
            return;
        }
        let focus = takes_focus(focus, window, cx);
        match opened {
            Opened::Logs(request) => self.open_logs(request.clone(), focus, window, cx),
            Opened::Shell(request) => self.open_shell(request.clone(), focus, window, cx),
        }
    }

    /// Whether the list, the cluster's or the open set's, is where the person can see it: covered,
    /// it works for nobody. Settings does not cover it: its modal leaves it in view around it.
    pub(super) fn lists_shown(&self, cx: &App) -> bool {
        !self.usage_panes_covered(cx)
    }

    /// As the workspace draws: tells the cluster's list whether another view covers it.
    pub(super) fn follow_list(&mut self, cx: &mut Context<Self>) {
        let shown = self.lists_shown(cx);
        if let Some(list) = &self.list
            && list.read(cx).is_shown() != shown
        {
            list.update(cx, |list, cx| list.set_shown(shown, cx));
        }
    }

    /// As the workspace draws: a Logs or Shell still waiting for an object that left the screen
    /// is dropped, the list learns whether the details it speaks of are shown, and the pane
    /// whether to keep its events current.
    pub(super) fn follow_screen(&mut self, cx: &mut Context<Self>) {
        let details = self.drawn_panes(cx).detail;
        if let Some(list) = &self.list
            && list.read(cx).details_shown() != details
        {
            list.update(cx, |list, cx| list.set_details_shown(details, cx));
        }
        let details = details && !self.settings_page.open;
        if let Some(detail) = &self.detail
            && detail.read(cx).is_on_screen() != details
        {
            detail.update(cx, |detail, cx| detail.set_on_screen(details, cx));
        }
        if let Some(detail) = self.detail.clone()
            && detail.read(cx).waits_for_the_pane()
            && self.shown_detail(cx).is_err()
        {
            detail.update(cx, |detail, cx| detail.drop_wait(cx));
        }
    }
}

/// `B`, without the handler of action `A`, which is bound on its own rule.
pub(super) struct Without<B, A>(B, PhantomData<A>);

impl<B, A> Without<B, A> {
    pub(super) fn new(bind: B) -> Self {
        Self(bind, PhantomData)
    }

    pub(super) fn into_inner(self) -> B {
        self.0
    }
}

impl<V: 'static, B: Bind<V>, A: Action> Bind<V> for Without<B, A> {
    fn bind<C: Action>(self, handler: Handler<V, C>) -> Self {
        if std::any::TypeId::of::<C>() == std::any::TypeId::of::<A>() {
            return self;
        }
        Self::new(self.0.bind(handler))
    }
}
