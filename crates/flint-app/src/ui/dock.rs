//! The bottom dock (#13): a resizable panel under the main area with one tab per session that
//! outlives navigation (UP-42): log tabs, shell tabs (#14), comparisons, port-forwards and Helm
//! releases. Tabs
//! keep running when the user switches clusters or views, and end only when closed. Each tab
//! names the cluster its session runs on and is pinned to it: the context and the API server it
//! pointed at ([`TabCluster`]). The strip scrolls the active tab into view, and a tab list at its
//! end names every tab. The dock's height is kept in `state.toml` (`[panes] dock`); its tabs are
//! not, since their sessions end with the app.
//!
//! # Adding a tab kind
//!
//! 1. Implement [`DockItem`] for the tab's view: its [`TabKey`] (so opening the same thing again
//!    shows the existing tab while it answers for it, [`dock_model::reopens`]), title, tooltip,
//!    [`TabStatus`] and focus handle. The view notifies when its title or status changes; the dock redraws the
//!    tab bar then.
//! 2. Add a [`DockTab`] variant holding the view's entity and a [`TabKey`] variant, and fill in
//!    the `match`es in this file ([`DockTab::item`], [`DockTab::view`], `observe`), and the
//!    workspace's `restart_tab` if its session can start again.
//! 3. Open it with [`Dock::open`] from wherever the user asks for it (the workspace opens log
//!    tabs on the detail pane's `OpenLogs`).
//! 4. Give its controls a registry scope and a `bind_actions`, and have the workspace forward
//!    them to the active tab of that kind (see `Workspace::register_actions`, which does it for
//!    [`Dock::active_log`] and [`Dock::active_terminal`]) and guard them, as for any view.

use std::cell::Cell;
use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;

use flint_core::ClusterId;
use flint_core::compare::CompareTarget;
use flint_core::settings::ClusterTag;

use gpui_kit::base::{TestSupportExt as _, TestTextExt as _};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, Theme, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::cluster_chip::{ClusterChip, TabMark, cluster_chip};
use super::cluster_tag::{ClusterMark, tag_mark, tag_text};
use super::compare::CompareView;
use super::confirm::{self, DialogText};
pub use super::dock_model::TabStatus;
use super::dock_model::{self, LiveSessions, StripFit, TabCluster, chip_labels, chip_tooltip};
use super::focus::release_unfocused_input;
use super::helm_view::HelmView;
use super::log_view::{LogRequest, LogView};
use super::menu_fit;
use super::menu_record;
use super::port_forward_view::{self, PortForwardsView};
use super::registry::{
    self, ActionError, ActivateTab, Bind, CloseActiveTab, CloseEndedTabs, CloseTab, CopyTabError,
    MaximizeDock, NextTab, OnView, PrevTab, ReconnectLogs, RestartShell, ScrollTabsLeft,
    ScrollTabsRight, ShowTabList, ToggleDock, ToggleTabErrorDetails,
};
use super::set_log_view::{SetLogRequest, SetLogView};
use super::terminal_model::{self, ShellEnd, ShellRequest};
use super::terminal_view::TerminalView;
use super::tooltip_text::{SHOW_DELAY, cap_width};

/// The dock's height before the user drags it.
pub const DEFAULT_HEIGHT: f32 = 280.;
/// The lowest the dock gets: its tab bar, a toolbar and a few lines.
pub const MIN_HEIGHT: f32 = 120.;
/// The dock leaves the main area at least this much: its headers and several list rows.
const MIN_MAIN_HEIGHT: f32 = 280.;
/// The same under the two-row header, whose controls can wrap onto one more line: its rows, detail
/// title and tabs, and a failed fetch's message with its Retry button then need about 280.
const MIN_MAIN_HEIGHT_TWO_ROW_HEADER: f32 = MIN_MAIN_HEIGHT + 16.;
/// What a tab whose context left kubeconfig says of it.
const REMOVED: &str = "This context is no longer in kubeconfig.";
/// What an empty dock says.
const EMPTY: &str = "No logs or shells open.";
/// The tab bar's height.
const TAB_BAR_HEIGHT: f32 = 28.;

/// The dock's height in a window `window_height` tall: as saved (or the default), within
/// [`MIN_HEIGHT`] and what leaves the main area [`MIN_MAIN_HEIGHT`], or
/// [`MIN_MAIN_HEIGHT_TWO_ROW_HEADER`] under a two-row header. The saved height is untouched, so
/// a taller window or another layout gets it back.
pub fn dock_height(saved: Option<u32>, window_height: f32, two_row_header: bool) -> f32 {
    let min_main = if two_row_header {
        MIN_MAIN_HEIGHT_TWO_ROW_HEADER
    } else {
        MIN_MAIN_HEIGHT
    };
    let max = (window_height - min_main).max(MIN_HEIGHT);
    saved
        .map_or(DEFAULT_HEIGHT, |h| h as f32)
        .clamp(MIN_HEIGHT, max)
}

/// What a tab's session reads or runs. With the tab's [`TabCluster`] it identifies the tab:
/// opening a request on the same cluster shows the open tab while it answers for it
/// ([`dock_model::reopens`]).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TabKey {
    Logs(LogRequest),
    Shell(ShellRequest),
    /// An object compared across clusters, opened from this context: no session.
    Compare(ClusterId, CompareTarget),
    /// The window's port-forward panel: one tab, whatever clusters its forwards run on.
    Forwards,
    /// A cluster's Helm releases: one tab per cluster and definition.
    Helm(ClusterId),
    /// One workload's logs on several clusters, merged (#1345): one session per cluster.
    SetLogs(SetLogRequest),
}

impl TabKey {
    /// The context the session runs on; empty for the forwards panel, whose rows each have one.
    pub fn context(&self) -> &str {
        match self {
            TabKey::Logs(request) => &request.cluster,
            TabKey::Shell(request) => &request.cluster,
            TabKey::Compare(cluster, _) | TabKey::Helm(cluster) => cluster,
            TabKey::Forwards => "",
            TabKey::SetLogs(request) => &request.origin,
        }
    }

    /// Whether the two would show one title on one cluster: the same session, or two shells
    /// whose long commands read the same once they are cut.
    fn reads_like(&self, other: &Self) -> bool {
        match (self, other) {
            (TabKey::Shell(a), TabKey::Shell(b)) => {
                a.cluster == b.cluster && a.title() == b.title()
            }
            _ => self == other,
        }
    }
}

/// What the dock needs from a tab's view.
pub trait DockItem {
    fn tab_key(&self) -> TabKey;
    /// The icon and spoken name that distinguish session types with the same title.
    fn tab_kind(&self) -> Option<(IconName, &'static str)> {
        None
    }
    fn tab_title(&self) -> SharedString;
    fn tab_tooltip(&self) -> SharedString;
    fn tab_status(&self) -> TabStatus;
    /// The status as the tab list says it: what the tab itself shows, if it says more.
    fn tab_status_text(&self) -> String {
        self.tab_status().word().to_owned()
    }
    /// What the tab should read and does not, in a few words, while it is at work: said on the
    /// tab itself, so a tab that is not shown does not pass for complete.
    fn tab_gap(&self) -> Option<String> {
        None
    }
    /// Focused when the tab is shown.
    fn tab_focus(&self) -> FocusHandle;
    /// Whether the tab still answers for its key beyond its status: a merged log tab whose
    /// cluster ended or was not read does not, so opening it again tries that cluster again.
    fn answers_again(&self) -> bool {
        true
    }
    /// Whether the tab, though it failed, tries again for the same key when asked: opening it
    /// again shows it instead of adding another.
    fn retries_when_opened(&self) -> bool {
        false
    }
    /// Whether the tab holds nothing of the connection it opened on, so opening its key again
    /// shows it on the connection of now, at the same server.
    fn is_as_good_as_new(&self) -> bool {
        false
    }
    /// Whether Reconnect Logs or Restart Shell can start its session again: once it ended or
    /// failed.
    fn can_restart(&self) -> bool {
        matches!(self.tab_status(), TabStatus::Ended | TabStatus::Failed)
    }
}

/// A tab's view, by kind.
#[derive(Clone)]
pub enum DockTab {
    Logs(Entity<LogView>),
    Shell(Entity<TerminalView>),
    Compare(Entity<CompareView>),
    Forwards(Entity<PortForwardsView>),
    Helm(Entity<HelmView>),
    SetLogs(Entity<SetLogView>),
}

impl DockTab {
    pub fn item<'a>(&self, cx: &'a App) -> &'a dyn DockItem {
        match self {
            DockTab::Logs(view) => view.read(cx),
            DockTab::Shell(view) => view.read(cx),
            DockTab::Compare(view) => view.read(cx),
            DockTab::Forwards(view) => view.read(cx),
            DockTab::Helm(view) => view.read(cx),
            DockTab::SetLogs(view) => view.read(cx),
        }
    }

    fn view(&self) -> AnyView {
        match self {
            DockTab::Logs(view) => view.clone().into(),
            DockTab::Shell(view) => view.clone().into(),
            DockTab::Compare(view) => view.clone().into(),
            DockTab::Forwards(view) => view.clone().into(),
            DockTab::Helm(view) => view.clone().into(),
            DockTab::SetLogs(view) => view.clone().into(),
        }
    }
}

struct Tab {
    id: u64,
    tab: DockTab,
    /// The cluster its session runs on: part of its identity, and drawn beside its title.
    cluster: TabCluster,
    /// Its context was re-pointed at another server since it opened.
    repointed: bool,
    /// Its cluster's colour tag, access and place beside the main area, as the workspace last
    /// said ([`Dock::set_marks`]).
    mark: TabMark,
    /// Which copy of its session this is: 1 for the first, one more than the highest copy beside
    /// it for a restarted or reconnected one ([`dock_model::copy_title`]).
    copy: u32,
    /// The title and status drawn, so the tab bar redraws only when they change, not for every
    /// snapshot of a chatty session.
    shown: (SharedString, TabStatus, String),
    _observe: Subscription,
}

impl Tab {
    /// Whether it belongs to one cluster, which it then names. The forwards panel holds those
    /// of every cluster, and names each over its forwards.
    fn names_a_cluster(&self) -> bool {
        !matches!(self.tab, DockTab::Forwards(_))
    }
}

/// Redraws the tab bar when tab `id`'s view changes its title or status.
fn observe(tab: &DockTab, id: u64, cx: &mut Context<Dock>) -> Subscription {
    match tab {
        DockTab::Logs(view) => cx.observe(view, move |dock, _, cx| dock.tab_changed(id, cx)),
        DockTab::Shell(view) => cx.observe(view, move |dock, _, cx| dock.tab_changed(id, cx)),
        DockTab::Compare(view) => cx.observe(view, move |dock, _, cx| dock.tab_changed(id, cx)),
        DockTab::Forwards(view) => cx.observe(view, move |dock, _, cx| dock.tab_changed(id, cx)),
        DockTab::Helm(view) => cx.observe(view, move |dock, _, cx| dock.tab_changed(id, cx)),
        DockTab::SetLogs(view) => cx.observe(view, move |dock, _, cx| dock.tab_changed(id, cx)),
    }
}

/// What the tab bar shows of a tab.
fn tab_shown(tab: &DockTab, cx: &App) -> (SharedString, TabStatus, String) {
    let item = tab.item(cx);
    (item.tab_title(), item.tab_status(), item.tab_status_text())
}

pub enum DockEvent {
    /// The dock opened or closed. If it lost focus on close, the workspace takes focus back.
    VisibilityChanged { visible: bool, lost_focus: bool },
    /// Reconnect Logs or Restart Shell asked for tab `0`'s session to start again: the
    /// workspace builds the new session, in a tab beside it ([`Dock::open_beside`]).
    Restart(u64),
}

impl EventEmitter<DockEvent> for Dock {}

pub struct Dock {
    tabs: Vec<Tab>,
    active: Option<u64>,
    visible: bool,
    /// It fills the main area, as the workspace last said ([`Dock::set_maximized`]).
    maximized: bool,
    /// The log tab whose session was last told it is shown ([`Dock::sync_shown_log`]).
    shown_log: Option<u64>,
    next_id: u64,
    focus: FocusHandle,
    /// The tab strip's layout, read for each tab's width and moved to the first tab shown.
    strip: ScrollHandle,
    /// Which tabs the strip shows, and the tab it is to bring into view ([`Strip`]).
    strip_state: Rc<Cell<Strip>>,
    /// Wheel travel not yet enough to move the strip by a tab.
    strip_wheel: Cell<f32>,
    /// The tab bar's width when last painted: when it changes, the active tab is brought into
    /// view again.
    strip_width: Rc<Cell<f32>>,
    /// The width of the buttons that end the tab bar, as last painted: the strip leaves room for
    /// them. 0 until painted.
    bar_buttons: Rc<Cell<f32>>,
    /// The tab bar's bounds when last painted: where the tab list opens.
    bar: Rc<Cell<Bounds<Pixels>>>,
    /// The open tab list, until it is dismissed.
    tab_menu: Option<(Entity<PopupMenu>, Subscription)>,
    /// Every kubeconfig context, and the chip each one's tabs show ([`chip_labels`]).
    /// `None` until kubeconfig has been read.
    contexts: Option<Vec<String>>,
    labels: HashMap<String, String>,
}

/// What the tab strip shows, kept between frames: the strip is laid out and measured while
/// painting, so its tabs are fitted then and drawn the next frame.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Strip {
    /// The first tab shown, as last asked for (the fit may move it back).
    first: usize,
    /// The active tab, as of the last render.
    active: Option<usize>,
    /// A tab to bring into view once the tabs are measured.
    reveal: Option<usize>,
    /// How many tabs there are, as of the last render.
    tabs: usize,
    /// The tabs' widths together, as last measured: when they change (a chip grew) the active
    /// tab is brought into view again.
    widths: f32,
    fit: StripFit,
}

#[derive(Clone, Copy)]
enum StripEdge {
    Left,
    Right,
}

impl Strip {
    fn step(&mut self, edge: StripEdge) {
        self.first = match edge {
            StripEdge::Left => self.first.saturating_sub(1),
            StripEdge::Right => {
                // A wider next tab may need more than one visible tab to move out.
                if let Some(tab) = self.fit.first_hidden_after() {
                    self.reveal = Some(tab);
                }
                (self.first + 1).min(self.tabs.saturating_sub(1))
            }
        };
    }
}

impl Dock {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Dock {
            tabs: Vec::new(),
            active: None,
            visible: false,
            maximized: false,
            shown_log: None,
            next_id: 1,
            focus: cx.focus_handle(),
            strip: ScrollHandle::new(),
            strip_state: Rc::default(),
            strip_wheel: Cell::new(0.),
            strip_width: Rc::default(),
            bar_buttons: Rc::default(),
            bar: Rc::default(),
            tab_menu: None,
            contexts: None,
            labels: HashMap::new(),
        }
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }

    pub fn tab_count(&self) -> usize {
        self.tabs.len()
    }

    /// The tabs' ids, left to right.
    #[cfg(test)]
    pub fn tab_ids(&self) -> Vec<u64> {
        self.tabs.iter().map(|t| t.id).collect()
    }

    pub fn active_id(&self) -> Option<u64> {
        self.active
    }

    pub fn tab(&self, id: u64) -> Option<&DockTab> {
        self.tabs.iter().find(|t| t.id == id).map(|t| &t.tab)
    }

    fn active_tab(&self) -> Option<&DockTab> {
        self.tab(self.active?)
    }

    /// Scrolls the tab strip so the active tab is in view (on the next layout): with many tabs
    /// a tab just opened or shown would otherwise sit past the strip's edge.
    fn reveal_active(&self) {
        if let Some(ix) = self
            .active
            .and_then(|id| self.tabs.iter().position(|t| t.id == id))
        {
            let mut strip = self.strip_state.get();
            strip.reveal = Some(ix);
            self.strip_state.set(strip);
        }
    }

    /// The tabs the strip shows, and how many are scrolled out of it.
    pub(in crate::ui) fn strip_fit(&self) -> StripFit {
        self.strip_state.get().fit
    }

    fn step_strip(&self, edge: StripEdge, cx: &mut Context<Self>) {
        let mut strip = self.strip_state.get();
        strip.step(edge);
        self.strip_state.set(strip);
        cx.notify();
    }

    /// Moves the strip by a tab for each [`dock_model::STRIP_STEP`] the wheel or trackpad travels.
    fn scroll_strip(&self, event: &ScrollEvent, window: &Window, cx: &mut Context<Self>) {
        let delta = event.delta.pixel_delta(window.line_height());
        let travel = if delta.x.is_zero() { delta.y } else { delta.x };
        let mut wheel = self.strip_wheel.get() + f32::from(travel);
        let mut strip = self.strip_state.get();
        let before = strip.first;
        // Travelling left (negative) shows the tabs further right, as scrolling does.
        while wheel <= -dock_model::STRIP_STEP {
            strip.step(StripEdge::Right);
            wheel += dock_model::STRIP_STEP;
        }
        while wheel >= dock_model::STRIP_STEP {
            strip.step(StripEdge::Left);
            wheel -= dock_model::STRIP_STEP;
        }
        self.strip_wheel.set(wheel);
        if strip.first != before {
            self.strip_state.set(strip);
            cx.notify();
        }
    }

    /// The log tab shown, if the dock is visible and showing one: where log actions go.
    pub fn active_log(&self) -> Option<&Entity<LogView>> {
        match self.active_tab().filter(|_| self.visible)? {
            DockTab::Logs(view) => Some(view),
            _ => None,
        }
    }

    /// The forwards tab shown, if the dock is visible and showing one.
    pub fn active_forwards(&self) -> Option<&Entity<PortForwardsView>> {
        match self.active_tab().filter(|_| self.visible)? {
            DockTab::Forwards(view) => Some(view),
            _ => None,
        }
    }

    /// The forwards panel, shown or not.
    pub fn forwards(&self) -> Option<&Entity<PortForwardsView>> {
        self.tabs.iter().find_map(|t| match &t.tab {
            DockTab::Forwards(view) => Some(view),
            _ => None,
        })
    }

    /// The shell tab shown, if the dock is visible and showing one: where terminal actions go.
    /// Every shell tab's view, shown or not.
    pub fn terminals(&self) -> impl Iterator<Item = &Entity<TerminalView>> {
        self.tabs.iter().filter_map(|t| match &t.tab {
            DockTab::Shell(view) => Some(view),
            _ => None,
        })
    }

    /// Every log tab's view, shown or not.
    pub fn log_views(&self) -> impl Iterator<Item = &Entity<LogView>> {
        self.tabs.iter().filter_map(|t| match &t.tab {
            DockTab::Logs(view) => Some(view),
            _ => None,
        })
    }

    /// The Helm tab shown, if the dock is visible and showing one: where its actions go.
    pub fn active_helm(&self) -> Option<&Entity<HelmView>> {
        match self.active_tab().filter(|_| self.visible)? {
            DockTab::Helm(view) => Some(view),
            _ => None,
        }
    }

    /// The merged log tab shown, if the dock is visible and showing one: where its actions go.
    pub fn active_set_logs(&self) -> Option<&Entity<SetLogView>> {
        match self.active_tab().filter(|_| self.visible)? {
            DockTab::SetLogs(view) => Some(view),
            _ => None,
        }
    }

    /// The compare tab shown, if the dock is visible and showing one: where its actions go.
    pub fn active_compare(&self) -> Option<&Entity<CompareView>> {
        match self.active_tab().filter(|_| self.visible)? {
            DockTab::Compare(view) => Some(view),
            _ => None,
        }
    }

    /// Every compare tab, shown or not.
    pub fn compare_tabs(&self) -> impl Iterator<Item = &Entity<CompareView>> {
        self.tabs.iter().filter_map(|t| match &t.tab {
            DockTab::Compare(view) => Some(view),
            _ => None,
        })
    }

    /// Every Helm tab, shown or not.
    pub fn helm_tabs(&self) -> impl Iterator<Item = &Entity<HelmView>> {
        self.tabs.iter().filter_map(|t| match &t.tab {
            DockTab::Helm(view) => Some(view),
            _ => None,
        })
    }

    pub fn active_terminal(&self) -> Option<&Entity<TerminalView>> {
        match self.active_tab().filter(|_| self.visible)? {
            DockTab::Shell(view) => Some(view),
            _ => None,
        }
    }

    /// The sessions closing the dock would end: its shells and following log tabs still at
    /// work, shown or not ([`dock_model::ends_a_session`]).
    pub fn live_sessions(&self, cx: &App) -> LiveSessions {
        self.live_sessions_where(None, false, cx)
    }

    /// [`Self::live_sessions`] of the tabs on `context`.
    pub fn live_sessions_on(&self, context: &str, cx: &App) -> LiveSessions {
        self.live_sessions_where(Some(context), false, cx)
    }

    /// [`Self::live_sessions_on`] and the Previous Logs still loading from `context`: all that
    /// a disconnect would cut off, which is what the sidebar's badge counts.
    pub fn open_sessions_on(&self, context: &str, cx: &App) -> LiveSessions {
        self.live_sessions_where(Some(context), true, cx)
    }

    /// How many port forwards on `cluster` have not ended, and how many failed.
    pub fn forward_counts_on(&self, cluster: &TabCluster, cx: &App) -> (usize, usize) {
        self.forwards()
            .map_or((0, 0), |view| view.read(cx).counts_on(cluster))
    }

    /// The running forwards, by cluster, as [`port_forward_view::describe_forwards`] takes them.
    pub fn forward_groups(&self, cx: &App) -> Vec<(String, Vec<String>)> {
        let Some(view) = self.forwards() else {
            return Vec::new();
        };
        let groups = view.read(cx).running_groups().into_iter();
        groups
            .map(|(cluster, rows)| {
                let lines = rows.into_iter().map(|(_, line)| line).collect();
                (cluster.context, lines)
            })
            .collect()
    }

    /// Ends the shells on `context` because of `reason`, saying `why` in each. Their output stays
    /// in the tab.
    pub fn end_shells_on(
        &mut self,
        context: &str,
        reason: ShellEnd,
        why: &str,
        cx: &mut Context<Self>,
    ) {
        for tab in self.tabs.iter().filter(|t| t.cluster.context == context) {
            if let DockTab::Shell(view) = &tab.tab
                && view.read(cx).is_live()
            {
                view.update(cx, |view, cx| view.end(reason, why.to_owned(), cx));
            }
        }
        cx.notify();
    }

    /// `loading_previous` counts a Previous Logs tab that has not finished reading: it ends on
    /// its own, so closing a window over it asks nothing, but a disconnect cuts it off.
    fn live_sessions_where(
        &self,
        context: Option<&str>,
        loading_previous: bool,
        cx: &App,
    ) -> LiveSessions {
        let mut live = LiveSessions::default();
        for (_, shell) in self.live_tabs(context, loading_previous, cx) {
            *(if shell {
                &mut live.shells
            } else {
                &mut live.logs
            }) += 1;
        }
        live
    }

    /// The tabs with a session [`Self::live_sessions_where`] counts, and whether each is a shell.
    fn live_tabs(
        &self,
        context: Option<&str>,
        loading_previous: bool,
        cx: &App,
    ) -> Vec<(&Tab, bool)> {
        let is_live = |t: &Tab| {
            // A merged log tab runs a session on each of its clusters, not only its own.
            // Its status says what is not read, not whether one is at work.
            if let DockTab::SetLogs(view) = &t.tab {
                let view = view.read(cx);
                return context.map_or_else(|| view.is_at_work(), |context| view.live_on(context));
            }
            if context.is_some_and(|context| t.cluster.context != context) {
                return false;
            }
            let item = t.tab.item(cx);
            let reads_to_end = match item.tab_key() {
                TabKey::Logs(request) => request.previous,
                TabKey::Shell(_) | TabKey::SetLogs(_) => false,
                // Runs no session: closing it ends nothing. Forwards say so in their tooltip.
                TabKey::Compare(..) | TabKey::Forwards | TabKey::Helm(_) => return false,
            };
            dock_model::ends_a_session(item.tab_status(), reads_to_end && !loading_previous)
        };
        self.tabs
            .iter()
            .filter(|t| is_live(t))
            .map(|t| (t, matches!(t.tab, DockTab::Shell(_))))
            .collect()
    }

    /// The tabs whose session ended or failed, which hold only output. The forwards panel is not
    /// one: its ended rows are cleared in it.
    pub fn ended_tabs(&self, cx: &App) -> Vec<u64> {
        self.tabs
            .iter()
            // By the session: a workload's tab whose streams all failed still follows its pods.
            .filter(|t| match &t.tab {
                DockTab::Logs(view) => view.read(cx).has_ended(),
                DockTab::SetLogs(view) => !view.read(cx).is_at_work(),
                DockTab::Shell(view) => {
                    let status = view.read(cx).tab_status();
                    matches!(status, TabStatus::Ended | TabStatus::Failed)
                }
                DockTab::Compare(_) | DockTab::Forwards(_) | DockTab::Helm(_) => false,
            })
            .map(|t| t.id)
            .collect()
    }

    /// Close Ended Dock Tabs: every tab of [`Self::ended_tabs`]. Nothing running ends, so
    /// nothing is asked.
    fn close_ended(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let had_focus = self.focus.contains_focused(window, cx);
        for id in self.ended_tabs(cx) {
            self.close_now(id, had_focus, window, cx);
        }
    }

    /// Of the tabs with something open on `cluster`, the next after the one shown: what the
    /// sidebar's badge counts there, its shells and logs, then its forwards.
    pub fn next_session_tab(&self, cluster: &TabCluster, cx: &App) -> Option<u64> {
        let live = self.live_tabs(Some(&cluster.context), true, cx);
        let mut ids: Vec<u64> = live.into_iter().map(|(tab, _)| tab.id).collect();
        if self.forward_counts_on(cluster, cx) != (0, 0) {
            let panel = self.tabs.iter().find(|t| !t.names_a_cluster());
            ids.extend(panel.map(|t| t.id));
        }
        let shown = self.shown_tab();
        let at = ids.iter().position(|id| Some(*id) == shown);
        ids.get(at.map_or(0, |at| (at + 1) % ids.len())).copied()
    }

    /// Shows the dock on tab `id` and focuses it.
    pub fn show(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        self.activate(id, window, cx);
    }

    /// Whether the dock fills the main area: what its button beside Hide then undoes.
    pub fn set_maximized(&mut self, maximized: bool, cx: &mut Context<Self>) {
        if self.maximized != maximized {
            self.maximized = maximized;
            cx.notify();
        }
    }

    /// The id of the tab whose session `key` names on `cluster` (its context and server).
    pub fn find(&self, key: &TabKey, cluster: &TabCluster, cx: &App) -> Option<u64> {
        // One per window, also once every forward in it has ended.
        if *key == TabKey::Forwards {
            let mut tabs = self.tabs.iter();
            return tabs.find(|t| !t.names_a_cluster()).map(|t| t.id);
        }
        self.tabs
            .iter()
            .find(|t| {
                let item = t.tab.item(cx);
                let as_new = item.is_as_good_as_new() && t.cluster.differs_only_in_binding(cluster);
                if t.repointed || (t.cluster != *cluster && !as_new) {
                    return false;
                }
                let reads_to_end = matches!(key, TabKey::Logs(request) if request.previous);
                item.tab_key() == *key
                    && (dock_model::reopens(item.tab_status(), reads_to_end)
                        || item.retries_when_opened()
                        || as_new)
                    && item.answers_again()
            })
            .map(|t| t.id)
    }

    /// The tab Reconnect Logs (`logs`) or Restart Shell acts on: the tab shown, if it is a log
    /// tab (a shell tab) whose session ended or failed.
    pub fn restartable(&self, logs: bool, cx: &App) -> Option<u64> {
        let id = self.active.filter(|_| self.visible)?;
        let tab = self.tab(id)?;
        let kind = matches!(
            (tab, logs),
            (DockTab::Logs(_), true) | (DockTab::Shell(_), false)
        );
        (kind && tab.item(cx).can_restart()).then_some(id)
    }

    /// The full error text of the tab shown, if it is a shell or log tab that failed.
    pub fn shown_error(&self, cx: &App) -> Option<String> {
        match self.active_tab().filter(|_| self.visible)? {
            DockTab::Shell(view) => view.read(cx).error_text(),
            DockTab::Logs(view) => view.read(cx).error_text(),
            _ => None,
        }
    }

    /// Shows or hides the full error text of the shown tab, when it has one.
    fn toggle_error_details(&mut self, cx: &mut Context<Self>) {
        match self.active_tab().filter(|_| self.visible).cloned() {
            Some(DockTab::Shell(view)) => view.update(cx, |view, cx| view.toggle_error_details(cx)),
            Some(DockTab::Logs(view)) => view.update(cx, |view, cx| view.toggle_error_details(cx)),
            _ => {}
        }
    }

    /// Puts the shown tab's error on the clipboard, saying so in the tab.
    fn copy_error(&mut self, cx: &mut Context<Self>) {
        match self.active_tab().filter(|_| self.visible).cloned() {
            Some(DockTab::Shell(view)) => view.update(cx, |view, cx| view.copy_error(cx)),
            Some(DockTab::Logs(view)) => view.update(cx, |view, cx| view.copy_error(cx)),
            _ => {}
        }
    }

    /// The copy number of a new tab for `key`: one more than the highest copy of the same
    /// session (or of one that reads the same, [`TabKey::reads_like`]) open now, so two tabs never show the same title. Closing the highest copy frees
    /// its number: the next one reuses it.
    fn next_copy(&self, key: &TabKey, cx: &App) -> u32 {
        1 + self
            .tabs
            .iter()
            .filter(|t| t.tab.item(cx).tab_key().reads_like(key))
            .map(|t| t.copy)
            .max()
            .unwrap_or(0)
    }

    /// Opens a new session built by `build`, on `cluster`, in a tab right after tab `id`, and
    /// shows it (Reconnect Logs, Restart Shell). The ended tab stays, with its lines or
    /// scrollback, until it is closed: starting again never discards output. Returns the new
    /// tab's id.
    pub fn open_beside(
        &mut self,
        id: u64,
        cluster: TabCluster,
        build: impl FnOnce(&mut Window, &mut Context<Self>) -> DockTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<u64> {
        let ix = self.tabs.iter().position(|t| t.id == id)?;
        let tab = build(window, cx);
        let copy = self.next_copy(&tab.item(cx).tab_key(), cx);
        let new = self.next_id;
        self.next_id += 1;
        let shown = tab_shown(&tab, cx);
        self.tabs.insert(
            ix + 1,
            Tab {
                id: new,
                _observe: observe(&tab, new, cx),
                tab,
                cluster,
                repointed: false,
                mark: TabMark::default(),
                copy,
                shown,
            },
        );
        self.tab_added(ix + 1, cx);
        self.activate(new, window, cx);
        Some(new)
    }

    fn title(&self, tab: &Tab, cx: &App) -> SharedString {
        let title = &tab.shown.0;
        if let DockTab::Logs(view) = &tab.tab {
            let namespace = view.read(cx).request().subject.namespace();
            if self.tabs.iter().any(|other| {
                other.id != tab.id
                    && other.copy == tab.copy
                    && other.shown.0 == *title
                    && matches!(other.tab, DockTab::Logs(_))
            }) {
                return format!("{title} ({namespace})").into();
            }
        }
        title.clone()
    }

    /// `tab`'s title and cluster, as its accessible label names them.
    fn spoken_title(&self, tab: &Tab, cx: &App) -> String {
        let title = dock_model::copy_title(&self.title(tab, cx), tab.copy);
        if !tab.names_a_cluster() {
            return title;
        }
        let kind = tab.tab.item(cx).tab_kind().map(|(_, kind)| kind);
        dock_model::full_title(kind, &title, &tab.cluster)
    }

    /// Tab `id`'s title and cluster, as its accessible label names them.
    #[cfg(test)]
    pub fn full_title(&self, id: u64, cx: &App) -> Option<String> {
        let tab = self.tabs.iter().find(|t| t.id == id)?;
        Some(self.spoken_title(tab, cx))
    }

    /// What the tab list says of tab `id`: its title, its cluster's chip and its status.
    pub fn list_entry(&self, id: u64, cx: &App) -> Option<String> {
        let tab = self.tabs.iter().find(|t| t.id == id)?;
        let item = tab.tab.item(cx);
        if !tab.names_a_cluster() {
            let (title, status) = (self.title(tab, cx), item.tab_status_text());
            return Some(format!("{title} · {status}"));
        }
        Some(dock_model::list_label(
            item.tab_kind().map(|(_, kind)| kind),
            &self.title(tab, cx),
            tab.copy,
            &self.label(&tab.cluster.context),
            &item.tab_status_text(),
        ))
    }

    /// The cluster tab `id`'s session runs on, and whether its context was re-pointed at
    /// another server since it opened.
    pub fn tab_cluster(&self, id: u64) -> Option<(&TabCluster, bool)> {
        self.tabs
            .iter()
            .find(|t| t.id == id)
            .map(|t| (&t.cluster, t.repointed))
    }

    /// Whether tab `id`'s context was re-pointed at another server since it opened.
    #[cfg(test)]
    pub fn is_repointed(&self, id: u64) -> bool {
        self.tabs.iter().any(|t| t.id == id && t.repointed)
    }

    /// The chip of `context`'s tabs: told apart from every other context in kubeconfig.
    fn label(&self, context: &str) -> String {
        match self.labels.get(context) {
            Some(label) => label.clone(),
            None => chip_labels(&[context.to_owned()])
                .remove(context)
                .unwrap_or_default(),
        }
    }

    /// Takes in kubeconfig's contexts, so chips tell apart contexts whose names read alike, and
    /// updates the chips. The active tab is scrolled into view again: chips before it may have
    /// grown.
    pub fn set_contexts(&mut self, contexts: Vec<String>, cx: &mut Context<Self>) {
        if self.contexts.as_ref() == Some(&contexts) {
            return;
        }
        self.contexts = Some(contexts);
        self.relabel(cx);
        self.reveal_active();
    }

    /// Whether `context` has left kubeconfig (its tabs keep running).
    fn is_removed(&self, context: &str) -> bool {
        self.contexts
            .as_ref()
            .is_some_and(|contexts| !contexts.iter().any(|c| c == context))
    }

    /// Labels every context in kubeconfig and every one with an open tab, so a tab on a
    /// context that left kubeconfig never reads like one still there, and tells the shells'
    /// toolbars.
    fn relabel(&mut self, cx: &mut Context<Self>) {
        let mut all = self.contexts.clone().unwrap_or_default();
        let tabs = self.tabs.iter().filter(|tab| tab.names_a_cluster());
        let tabs = tabs.map(|tab| tab.cluster.context.clone());
        let forwards = self.forward_clusters(cx).into_iter();
        for context in tabs.chain(forwards.map(|cluster| cluster.context)) {
            if !all.contains(&context) {
                all.push(context);
            }
        }
        self.labels = chip_labels(&all);
        for ix in 0..self.tabs.len() {
            self.show_cluster(ix, cx);
        }
        cx.notify();
    }

    /// Labels a new tab `ix`: a context no chip covers yet (one that left kubeconfig) is labelled
    /// with the others, so its chip reads unlike theirs.
    fn tab_added(&mut self, ix: usize, cx: &mut Context<Self>) {
        if !self.tabs[ix].names_a_cluster() {
            return;
        }
        if self.labels.contains_key(&self.tabs[ix].cluster.context) {
            self.show_cluster(ix, cx);
        } else {
            self.relabel(cx);
        }
    }

    /// Tells tab `ix`'s view (a shell's toolbar) its chip.
    fn show_cluster(&self, ix: usize, cx: &mut Context<Self>) {
        let chip = self.chip(&self.tabs[ix]);
        if let DockTab::Shell(view) = &self.tabs[ix].tab {
            view.update(cx, |view, cx| view.set_cluster(chip, cx));
        }
    }

    /// The chip of `tab`'s cluster.
    fn chip(&self, tab: &Tab) -> ClusterChip {
        self.chip_of(&tab.cluster, tab.repointed, tab.mark.clone())
    }

    /// The chip of `cluster`, whose context was `repointed` since, with `mark`.
    fn chip_of(&self, cluster: &TabCluster, repointed: bool, mark: TabMark) -> ClusterChip {
        let removed = self.is_removed(&cluster.context);
        let mut tooltip = chip_tooltip(cluster);
        if removed {
            tooltip.push_str(&format!("\n{REMOVED}"));
        }
        ClusterChip {
            label: self.label(&cluster.context).into(),
            tooltip: tooltip.into(),
            stale: repointed || removed,
            mark,
        }
    }

    /// The clusters the forwards panel names, each on the server its forwards are for.
    pub fn forward_clusters(&self, cx: &App) -> Vec<TabCluster> {
        self.forwards()
            .map(|view| view.read(cx).clusters())
            .unwrap_or_default()
    }

    /// Takes in what each of [`Self::forward_clusters`] shows now, and whether its context
    /// points elsewhere, for its chip in the panel and the questions about its forwards.
    pub fn set_forward_marks(
        &mut self,
        marks: Vec<(TabCluster, bool, TabMark)>,
        cx: &mut Context<Self>,
    ) {
        let Some(view) = self.forwards().cloned() else {
            return;
        };
        let unnamed = |(cluster, ..): &(TabCluster, bool, TabMark)| {
            !self.labels.contains_key(&cluster.context)
        };
        if marks.iter().any(unnamed) {
            self.relabel(cx);
        }
        let chips = marks
            .into_iter()
            .map(|(cluster, repointed, mark)| {
                let chip = self.chip_of(&cluster, repointed, mark);
                (cluster, chip)
            })
            .collect();
        view.update(cx, |view, cx| view.set_chips(chips, cx));
    }

    /// Each tab that runs on one cluster: its id, that cluster, and whether it is a shell. A
    /// merged log and a comparison read several, and the forwards panel holds several, so none
    /// of them wears one's colour.
    pub fn clusters(&self) -> impl Iterator<Item = (u64, &TabCluster, bool)> {
        self.tabs
            .iter()
            .filter(|t| t.names_a_cluster())
            .filter(|t| !matches!(t.tab, DockTab::SetLogs(_) | DockTab::Compare(_)))
            .map(|t| (t.id, &t.cluster, matches!(t.tab, DockTab::Shell(_))))
    }

    /// The clusters of the running forwards in `ends`, each on the server that forward is for.
    pub fn ending_forward_clusters(&self, ends: &BTreeSet<u64>, cx: &App) -> Vec<TabCluster> {
        let groups = self.forwards().map(|view| view.read(cx).running_groups());
        groups
            .into_iter()
            .flatten()
            .filter(|(_, rows)| rows.iter().any(|(id, _)| ends.contains(id)))
            .map(|(cluster, _)| cluster)
            .collect()
    }

    /// The clusters of the sessions [`Self::live_sessions_on`] counts on `context`: one context
    /// may have been on several servers since they opened.
    pub fn live_clusters_on(&self, context: &str, cx: &App) -> Vec<TabCluster> {
        self.live_tabs(Some(context), false, cx)
            .into_iter()
            .map(|(tab, _)| {
                let server = match &tab.tab {
                    DockTab::SetLogs(view) => view.read(cx).live_server(context),
                    _ => Some(tab.cluster.server.clone()),
                };
                (context, server)
            })
            // Opened with no server of its own, it reads the one the context is on now.
            .filter_map(|(context, server)| Some(TabCluster::new(context, server?.as_deref())))
            .collect()
    }

    fn tag_of(&self, id: u64) -> Option<ClusterTag> {
        self.tabs.iter().find(|t| t.id == id)?.mark.tag()
    }

    /// What the cluster of tab `id` shows now, for a question about its session.
    pub fn tab_mark(&self, id: u64) -> Option<ClusterMark> {
        self.tabs.iter().find(|t| t.id == id)?.mark.mark.clone()
    }

    /// Whether [`Self::set_marks`] with `marks` would change nothing.
    pub fn has_marks(&self, marks: &[(u64, TabMark)]) -> bool {
        marks
            .iter()
            .all(|(id, mark)| self.tabs.iter().any(|t| t.id == *id && t.mark == *mark))
    }

    /// Takes in what each tab's cluster shows now, for its chip and the questions about it.
    pub fn set_marks(&mut self, marks: Vec<(u64, TabMark)>, cx: &mut Context<Self>) {
        for (id, mark) in marks {
            if let Some(ix) = self.tabs.iter().position(|t| t.id == id)
                && self.tabs[ix].mark != mark
            {
                self.tabs[ix].mark = mark;
                self.show_cluster(ix, cx);
                cx.notify();
            }
        }
    }

    /// Ends the shells whose context now points at another API server than when they opened
    /// (`server_of` gives a context's server now, `None` for a context that is gone, which is
    /// left alone). A shell stays connected to the server it started on; its tab would
    /// otherwise claim the context's new cluster. Log tabs are left to the core, which checks
    /// their context again and ends them itself.
    pub fn check_servers(
        &mut self,
        server_of: impl Fn(&str) -> Option<Option<String>>,
        cx: &mut Context<Self>,
    ) {
        for ix in 0..self.tabs.len() {
            let tab = &mut self.tabs[ix];
            if tab.repointed {
                continue;
            }
            let Some(now) = server_of(&tab.cluster.context) else {
                continue;
            };
            if tab.cluster.is_at(now.as_deref()) {
                continue;
            }
            tab.repointed = true;
            // A shell that already ended keeps saying how it ended.
            if let DockTab::Shell(view) = &tab.tab
                && view.read(cx).is_live()
            {
                let note = dock_model::repointed_note(&tab.cluster.context);
                view.update(cx, |view, cx| view.end(ShellEnd::ContextMoved, note, cx));
            }
            self.show_cluster(ix, cx);
            cx.notify();
        }
    }

    /// [`ActivateTab`] and [`CloseTab`] take the id of an open tab.
    pub fn check_tab<A: Action>(&self, id: u64) -> Result<(), ActionError> {
        match self.tab(id) {
            Some(_) => Ok(()),
            None => Err(ActionError::rejected::<A>(format!("no dock tab {id}"))),
        }
    }

    /// Shows the tab for `key`, building it with `build` if none is open, and focuses it.
    /// Returns its id.
    pub fn open(
        &mut self,
        key: TabKey,
        cluster: TabCluster,
        build: impl FnOnce(&mut Window, &mut Context<Self>) -> DockTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> u64 {
        let id = self.add(key, cluster, build, window, cx);
        self.activate(id, window, cx);
        id
    }

    /// Adds the tab for `key` (built by `build`) behind the active one, unless it is open: for
    /// a tab that opens while the user works in another tab, which keeps the dock and focus.
    pub fn add(
        &mut self,
        key: TabKey,
        cluster: TabCluster,
        build: impl FnOnce(&mut Window, &mut Context<Self>) -> DockTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> u64 {
        if let Some(id) = self.find(&key, &cluster, cx) {
            if let Some(tab) = self
                .tabs
                .iter_mut()
                .find(|t| t.id == id && t.names_a_cluster())
            {
                tab.cluster = cluster;
            }
            return id;
        }
        let tab = build(window, cx);
        let copy = self.next_copy(&tab.item(cx).tab_key(), cx);
        let id = self.next_id;
        self.next_id += 1;
        let shown = tab_shown(&tab, cx);
        self.tabs.push(Tab {
            id,
            _observe: observe(&tab, id, cx),
            tab,
            cluster,
            repointed: false,
            mark: TabMark::default(),
            copy,
            shown,
        });
        self.tab_added(self.tabs.len() - 1, cx);
        if self.active.is_none() {
            self.active = Some(id);
            self.set_visible(true, false, cx);
            self.reveal_active();
        }
        self.sync_shown_log(cx);
        cx.notify();
        id
    }

    /// Whether keyboard focus is in the dock (one of its tabs).
    pub fn has_focus(&self, window: &Window, cx: &App) -> bool {
        self.focus.contains_focused(window, cx)
    }

    /// Redraws the tab bar when tab `id`'s title or status changed.
    fn tab_changed(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(ix) = self.tabs.iter().position(|t| t.id == id) else {
            return;
        };
        let now = tab_shown(&self.tabs[ix].tab, cx);
        if self.tabs[ix].shown != now {
            self.tabs[ix].shown = now;
            cx.notify();
        }
    }

    /// Tells the log sessions which tab is shown, if any: the shared log memory budget trims
    /// the tabs viewed least recently first, and never the one shown. Run where the shown tab
    /// or the dock's visibility changes, and on every render for anything else (a hidden dock
    /// is not drawn, so hiding it cannot rely on the render).
    fn sync_shown_log(&mut self, cx: &App) {
        let shown = self.shown_tab();
        for tab in &self.tabs {
            match &tab.tab {
                DockTab::Shell(view) => view.read(cx).set_dock_shown(shown == Some(tab.id)),
                DockTab::Forwards(view) => view.read(cx).set_on_screen(shown == Some(tab.id)),
                _ => {}
            }
        }
        let now = self
            .active
            .filter(|_| self.visible)
            .filter(|id| matches!(self.tab(*id), Some(DockTab::Logs(_) | DockTab::SetLogs(_))));
        if now == self.shown_log {
            return;
        }
        for (id, shown) in [(self.shown_log, false), (now, true)] {
            match id.and_then(|id| self.tab(id)) {
                Some(DockTab::Logs(view)) => view.read(cx).set_shown(shown),
                Some(DockTab::SetLogs(view)) => view.read(cx).set_shown(shown),
                _ => {}
            }
        }
        self.shown_log = now;
    }

    /// Shows the dock with tab `id` and focuses it.
    fn activate(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if self.tab(id).is_none() {
            return;
        }
        self.dismiss_forward_menu(cx);
        self.active = Some(id);
        self.set_visible(true, false, cx);
        self.reveal_active();
        self.focus_active(window, cx);
        self.sync_shown_log(cx);
        cx.notify();
    }

    fn focus_active(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab) = self.active_tab() {
            let focus = tab.item(cx).tab_focus();
            window.focus(&focus, cx);
        }
    }

    /// Closes an open forward row menu: a tab that is hidden or left is not drawn, so it
    /// cannot notice that its menu lost focus.
    fn dismiss_forward_menu(&self, cx: &mut App) {
        if let Some(view) = self.forwards().cloned() {
            view.update(cx, |view, cx| view.dismiss_menu(cx));
        }
    }

    /// The focus target of the visible dock, including when it is empty.
    pub(super) fn visible_focus(&self, cx: &App) -> FocusHandle {
        self.shown_tab_focus(cx)
            .unwrap_or_else(|| self.focus.clone())
    }

    /// Reports visibility changes even when focus is elsewhere.
    fn set_visible(&mut self, visible: bool, lost_focus: bool, cx: &mut Context<Self>) {
        if self.visible != visible {
            self.visible = visible;
            cx.emit(DockEvent::VisibilityChanged {
                visible,
                lost_focus,
            });
        }
    }

    /// Closes tab `id` (its close button, Close Tab, Cmd-W and the File menu's Close Dock Tab
    /// all come here), asking first if it holds a shell still running: closing ends
    /// Flint's connection to it, and what runs in the pod may go on. Enter cancels that question; only its OK closes the tab.
    fn close(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        // Read before the question takes focus: confirming hands it on as closing at once does.
        let had_focus = self.focus.contains_focused(window, cx);
        let Some(dialog) = self.close_question(id, cx) else {
            self.close_now(id, had_focus, window, cx);
            return;
        };
        let dock = cx.weak_entity();
        let marked = dock.clone();
        // The clusters whose forwards the question names, which the panel marks one by one.
        let forwards: Option<Vec<TabCluster>> = match self.tab(id) {
            Some(DockTab::Forwards(view)) => {
                let groups = view.read(cx).running_groups().into_iter();
                Some(groups.map(|(cluster, _)| cluster).collect())
            }
            _ => None,
        };
        let marks = move |cx: &App| {
            let Some(dock) = marked.upgrade() else {
                return Vec::new();
            };
            let dock = dock.read(cx);
            match (&forwards, dock.forwards()) {
                (Some(clusters), Some(view)) => view.read(cx).marks(clusters),
                (Some(_), None) => Vec::new(),
                (None, _) => {
                    let tab = dock.tabs.iter().find(|t| t.id == id);
                    let mark = tab.and_then(|tab| tab.mark.mark.clone());
                    mark.into_iter().collect()
                }
            }
        };
        confirm::open_marked(window, cx, dialog, marks, move |window, cx| {
            let _ = dock.update(cx, |dock, cx| dock.close_now(id, had_focus, window, cx));
        });
    }

    /// What closing tab `id` asks first, if anything: whether to end its shell, while that shell
    /// runs (or is still connecting), or to stop its port forwards, while any runs. Other tabs,
    /// and a shell or forwards tab that ended, close at once.
    pub(in crate::ui) fn close_question(&self, id: u64, cx: &App) -> Option<DialogText> {
        let view = match self.tab(id)? {
            DockTab::Shell(view) => view,
            DockTab::Forwards(_) => {
                let groups = self.forward_groups(cx);
                return (port_forward_view::count_forwards(&groups) > 0).then(|| {
                    port_forward_view::ending_dialog(
                        "Stop port forwards?",
                        "Closing this tab",
                        "Stop Forwards",
                        "close-forwards-description",
                        &groups,
                    )
                });
            }
            _ => return None,
        };
        let view = view.read(cx);
        if !view.is_live() {
            return None;
        }
        let (title, text) = terminal_model::close_question(view.request());
        Some(DialogText {
            title,
            text,
            ok: "Close Shell".into(),
            cancel: "Cancel".into(),
            id: "close-shell-description",
            default_cancel: true,
        })
    }

    /// Closes tab `id`, ending its session. The tab next to it is shown; closing the last one
    /// hides the dock. If the dock `had_focus` when the close was asked for, focus moves to the
    /// tab shown next, or back to the workspace.
    fn close_now(&mut self, id: u64, had_focus: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.tabs.iter().position(|t| t.id == id) else {
            return;
        };
        self.tabs.remove(ix);
        if self.active == Some(id) {
            self.active = self
                .tabs
                .get(ix)
                .or_else(|| ix.checked_sub(1).and_then(|i| self.tabs.get(i)))
                .map(|t| t.id);
            if self.active.is_some() {
                if had_focus {
                    self.focus_active(window, cx);
                }
            } else {
                self.set_visible(false, had_focus, cx);
                if had_focus {
                    // Not left on the closed tab: the dock holds it until its owner takes it.
                    window.focus(&self.focus, cx);
                }
            }
        }
        // The closed tab's search field, focused now or when another tab was shown.
        release_unfocused_input(window, cx);
        // Closing a tab before the active one moves it left, maybe out of view.
        self.reveal_active();
        self.sync_shown_log(cx);
        cx.notify();
    }

    fn toggle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let lost_focus = self.visible && self.has_focus(window, cx);
        self.dismiss_forward_menu(cx);
        self.set_visible(!self.visible, lost_focus, cx);
        if self.visible {
            self.focus_active(window, cx);
        }
        // Hidden, the dock is not drawn, so it says so here.
        self.sync_shown_log(cx);
        cx.notify();
    }

    /// Shows the tab `step` places to the right (left, when negative), wrapping around.
    fn cycle(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        let count = self.tabs.len() as isize;
        let Some(ix) = self
            .active
            .and_then(|id| self.tabs.iter().position(|t| t.id == id))
        else {
            return;
        };
        if count < 2 {
            return;
        }
        let next = (ix as isize + step).rem_euclid(count) as usize;
        let id = self.tabs[next].id;
        self.activate(id, window, cx);
    }

    /// Opens the tab list under the tab bar's end: every tab with its cluster and status;
    /// picking one shows it. Shows the dock first if it is hidden.
    fn show_tab_list(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.tabs.is_empty() {
            return;
        }
        self.set_visible(true, false, cx);
        let entries: Vec<(u64, String, bool)> = self
            .tabs
            .iter()
            .filter_map(|tab| {
                let label = self.list_entry(tab.id, cx)?;
                Some((tab.id, label, self.active == Some(tab.id)))
            })
            .collect();
        let dock = cx.weak_entity();
        let menu = PopupMenu::build(window, cx, move |menu, window, cx| {
            menu_fit::dismiss_when_shrunk(window, cx);
            let menu = menu_fit::fit_menu(menu, window);
            menu_record::record(cx, "dock-tab-list", || {
                entries
                    .iter()
                    .map(|(_, label, active)| menu_record::Entry {
                        label: label.clone(),
                        enabled: true,
                        checked: Some(*active),
                    })
                    .collect()
            });
            entries.iter().fold(menu, |menu, (id, label, active)| {
                menu.item(
                    tab_list_item(dock.clone(), *id, label.clone().into())
                        .checked(*active)
                        .on_click(registry::on_click(ActivateTab { tab: *id })),
                )
            })
        });
        // Where focus goes back to when the list closes without anything else taking it
        // (Escape, a click on nothing focusable). A picked tab, or what a click elsewhere
        // focused, keeps it.
        let before = window.focused(cx);
        let own = menu.focus_handle(cx);
        own.focus(window, cx);
        let dismissed = cx.subscribe_in(
            &menu,
            window,
            move |dock, _, _: &DismissEvent, window, cx| {
                dock.tab_menu = None;
                cx.notify();
                // After the click that dismissed it has run, so what it focused is known.
                let (before, own) = (before.clone(), own.clone());
                cx.defer_in(window, move |dock, window, cx| {
                    let stranded = match window.focused(cx) {
                        None => true,
                        Some(focused) => focused == own,
                    };
                    if !stranded {
                        return;
                    }
                    match before {
                        Some(before) => window.focus(&before, cx),
                        None => dock.focus_active(window, cx),
                    }
                });
            },
        );
        self.tab_menu = Some((menu, dismissed));
        cx.notify();
    }

    /// The open tab list, for tests.
    #[cfg(test)]
    pub(in crate::ui) fn tab_menu_for_tests(&self) -> Option<Entity<PopupMenu>> {
        self.tab_menu.as_ref().map(|(menu, _)| menu.clone())
    }

    /// The tab shown, if the dock is visible and has one: what Close Dock Tab closes.
    pub fn shown_tab(&self) -> Option<u64> {
        self.active.filter(|_| self.visible)
    }

    /// The focus of the tab shown, if any: where Tab moves focus to in the dock (UP-33).
    pub fn shown_tab_focus(&self, cx: &App) -> Option<FocusHandle> {
        self.shown_tab()?;
        Some(self.active_tab()?.item(cx).tab_focus())
    }

    /// The dock's actions on the tab shown, for [`Bind`]: bound only while a tab is shown
    /// ([`Dock::shown_tab`]), so the File menu's Close Dock Tab is disabled otherwise. Cmd-W
    /// then falls through to its lower-precedence binding, Close Window (#177).
    pub fn bind_shown_tab_actions<B: Bind<Self>>(bind: B) -> B {
        bind.bind::<CloseActiveTab>(|dock, _, window, cx| match dock.shown_tab() {
            Some(id) => dock.close(id, window, cx),
            None => cx.propagate(),
        })
    }

    /// Every other dock action and its handler, for [`Bind`].
    pub fn bind_actions<B: Bind<Self>>(bind: B) -> B {
        bind.bind::<ToggleDock>(|dock, _, window, cx| dock.toggle(window, cx))
            .bind::<CloseEndedTabs>(|dock, _, window, cx| dock.close_ended(window, cx))
            .bind::<ShowTabList>(|dock, _, window, cx| dock.show_tab_list(window, cx))
            .bind::<ScrollTabsLeft>(|dock, _, _, cx| dock.step_strip(StripEdge::Left, cx))
            .bind::<ScrollTabsRight>(|dock, _, _, cx| dock.step_strip(StripEdge::Right, cx))
            .bind::<NextTab>(|dock, _, window, cx| dock.cycle(1, window, cx))
            .bind::<PrevTab>(|dock, _, window, cx| dock.cycle(-1, window, cx))
            .bind::<ActivateTab>(|dock, action, window, cx| {
                match dock.check_tab::<ActivateTab>(action.tab) {
                    Ok(()) => dock.activate(action.tab, window, cx),
                    Err(e) => tracing::warn!("{e}"),
                }
            })
            .bind::<ReconnectLogs>(|dock, _, _, cx| match dock.restartable(true, cx) {
                Some(id) => cx.emit(DockEvent::Restart(id)),
                // Not ours (a running tab, or a shell): let Cmd-R reach Restart Shell or Refresh.
                None => cx.propagate(),
            })
            .bind::<RestartShell>(|dock, _, _, cx| match dock.restartable(false, cx) {
                Some(id) => cx.emit(DockEvent::Restart(id)),
                None => cx.propagate(),
            })
            .bind::<CopyTabError>(|dock, _, _, cx| dock.copy_error(cx))
            .bind::<ToggleTabErrorDetails>(|dock, _, _, cx| dock.toggle_error_details(cx))
            .bind::<CloseTab>(|dock, action, window, cx| {
                match dock.check_tab::<CloseTab>(action.tab) {
                    Ok(()) => dock.close(action.tab, window, cx),
                    Err(e) => tracing::warn!("{e}"),
                }
            })
    }

    fn render_tab(&self, tab: &Tab, theme: &Theme, cx: &App) -> AnyElement {
        let item = tab.tab.item(cx);
        let active = self.active == Some(tab.id);
        let title = self.title(tab, cx);
        let kind = item.tab_kind();
        let label = self.spoken_title(tab, cx);
        let label = format!("{label}, {}", item.tab_status_text());
        let tag = tab.mark.tag();
        let label = match tag {
            Some(tag) => format!("{label}, colour tag {}", tag.label()),
            None => label,
        };
        let mut tooltip = item.tab_tooltip().to_string();
        if let Some(server) = &tab.cluster.server {
            tooltip.push_str(&format!(" ({})", flint_core::redact::server_origin(server)));
        }
        if tab.repointed {
            tooltip.push_str("\nIts context now points at a different API server.");
        }
        let removed = tab.names_a_cluster() && self.is_removed(&tab.cluster.context);
        if removed {
            tooltip.push_str(&format!("\n{REMOVED}"));
        }
        if let Some(tag) = tag {
            tooltip.push_str(&format!("\n{}", tag_text(tag)));
        }
        if let Some(gap) = item.tab_gap() {
            tooltip.push_str(&format!("\nNot everything is read: {gap}"));
        }
        let status = item.tab_status();
        let dot = match status {
            TabStatus::Starting | TabStatus::Read | TabStatus::Ended => theme.muted_foreground,
            TabStatus::Live => theme.success,
            TabStatus::Partial | TabStatus::Retrying => theme.warning,
            TabStatus::Failed => theme.danger,
        };
        let id = tab.id;
        h_flex()
            .id(("dock-tab", id as usize))
            .h_full()
            .flex_none()
            .pl_2()
            .when(kind.is_some(), |el| el.pl(px(6.)))
            .pr_1()
            .gap_1()
            .text_xs()
            .border_r_1()
            .border_color(theme.border)
            .cursor_pointer()
            .relative()
            .role(Role::Tab)
            .aria_label(label)
            .aria_selected(active)
            .map(|el| {
                if active {
                    el.bg(theme.tab_active)
                        .text_color(theme.tab_active_foreground)
                        // The accent marks the active tab, as it marks selections.
                        .child(
                            div()
                                .absolute()
                                .top_0()
                                .left_0()
                                .right_0()
                                .h(px(2.))
                                .bg(theme.primary),
                        )
                } else {
                    el.bg(theme.tab)
                        .text_color(theme.tab_foreground)
                        .hover(|el| el.bg(theme.tab_active))
                }
            })
            .on_click(registry::on_click(ActivateTab { tab: id }))
            .when_some(kind, |el, (icon, _)| {
                el.child(Icon::new(icon).xsmall().flex_none())
            })
            // Hollow until its session runs: a filled muted dot is one that ended.
            .child(super::theme::status_dot(dot, status != TabStatus::Starting).flex_none())
            // The tab's own tooltip names the context and server.
            .when(tab.names_a_cluster(), |el| {
                el.child(cluster_chip(
                    ("dock-tab-cluster", id as usize),
                    &self.chip(tab),
                    false,
                    theme,
                ))
            })
            .child(
                div()
                    .flex_none()
                    .whitespace_nowrap()
                    .font_family(theme.mono_font_family.clone())
                    .map(|el| {
                        let title = dock_model::shown_copy_title(&title, tab.copy);
                        el.child(title.clone()).test_text(title)
                    }),
            )
            .child(
                Button::new(("dock-tab-close", id as usize))
                    .accessibility_label("Close tab")
                    .icon(IconName::Close)
                    .xsmall()
                    .ghost()
                    .tab_stop(false)
                    .tooltip(format!("Close tab ({})", registry::key_hint("secondary-w")))
                    .on_click(registry::on_click_contained(CloseTab { tab: id })),
            )
            .tooltip(move |window, cx| cap_width(Tooltip::new(tooltip.clone())).build(window, cx))
            .tooltip_show_delay(SHOW_DELAY)
            .test_support()
            .into_any_element()
    }
}

impl Dock {
    /// The button that lists every tab (title, cluster and status) and shows the one picked:
    /// how to reach a tab scrolled out of the strip ([`ShowTabList`]).
    fn render_tab_list(&self) -> impl IntoElement {
        Button::new("dock-tab-list")
            .accessibility_label("All tabs")
            .icon(IconName::ChevronsUpDown)
            .xsmall()
            .ghost()
            .tab_stop(false)
            .tooltip(format!(
                "All tabs ({})",
                registry::key_hint("secondary-shift-j")
            ))
            .on_click(registry::on_click(ShowTabList))
    }

    /// Scrolls one tab toward the hidden tabs on this side of the strip.
    fn render_hidden_edge(
        &self,
        edge: StripEdge,
        fit: StripFit,
        theme: &Theme,
    ) -> impl IntoElement {
        let (button, hidden) = match edge {
            StripEdge::Left => (
                Button::new("dock-tabs-left")
                    .accessibility_label("Scroll tabs left")
                    .icon(IconName::ChevronLeft)
                    .on_click(registry::on_click(ScrollTabsLeft)),
                fit.hidden_before(),
            ),
            StripEdge::Right => (
                Button::new("dock-tabs-right")
                    .accessibility_label("Scroll tabs right")
                    .icon(IconName::ChevronRight)
                    .on_click(registry::on_click(ScrollTabsRight)),
                fit.hidden_after(),
            ),
        };
        button
            .xsmall()
            .ghost()
            .tab_stop(false)
            .disabled(hidden == 0)
            .flex_none()
            .w(px(dock_model::STRIP_EDGE))
            .text_color(if hidden > 0 {
                theme.foreground
            } else {
                theme.muted_foreground.opacity(0.4)
            })
    }

    /// How many tabs are out of the strip, as a button that lists every tab: how to reach them.
    fn render_hidden_count(&self, fit: StripFit) -> impl IntoElement {
        div().flex_none().w(px(dock_model::STRIP_COUNT)).child(
            Button::new("dock-tabs-hidden")
                .accessibility_label(format!("{} hidden tabs", fit.hidden()))
                .label(format!("+{}", fit.hidden()))
                .xsmall()
                .ghost()
                .tab_stop(false)
                .tooltip(dock_model::hidden_tabs_tip(fit))
                .on_click(registry::on_click(ShowTabList)),
        )
    }

    fn render_maximize(&self) -> impl IntoElement {
        let (icon, name) = match self.maximized {
            true => (IconName::Minimize, "Restore the dock"),
            false => (IconName::Maximize, "Maximize the dock"),
        };
        Button::new("dock-maximize")
            .accessibility_label(name)
            .icon(icon)
            .xsmall()
            .ghost()
            .tab_stop(false)
            .tooltip(format!(
                "{name} ({})",
                registry::key_hint("secondary-alt-j")
            ))
            .on_click(registry::on_click(MaximizeDock))
    }

    fn render_hide(&self) -> impl IntoElement {
        Button::new("dock-hide")
            .accessibility_label("Hide the dock")
            .icon(IconName::ChevronDown)
            .xsmall()
            .ghost()
            .tab_stop(false)
            .tooltip(format!(
                "Hide the dock ({})",
                registry::key_hint("secondary-j")
            ))
            .on_click(registry::on_click(ToggleDock))
    }

    /// What the dock shows with no tab open, instead of a tab strip: how to open one.
    fn render_empty(&self, theme: &Theme) -> AnyElement {
        v_flex()
            .id("dock-empty")
            .flex_1()
            .relative()
            .items_center()
            .justify_center()
            .gap_1()
            .text_sm()
            .text_color(theme.muted_foreground)
            .child(div().child(EMPTY).test_text(EMPTY))
            .child(div().text_xs().child(format!(
                "Right-click a pod or workload and choose Logs ({}) or Shell ({}).",
                registry::key_hint("secondary-l"),
                registry::key_hint("secondary-shift-e")
            )))
            .test_support()
            .into_any_element()
    }
}

/// Tab `id`'s entry in the open tab list, with its status and its cluster's colour tag as they
/// are now; `label` once the tab is gone.
fn tab_list_item(dock: WeakEntity<Dock>, id: u64, label: SharedString) -> PopupMenuItem {
    PopupMenuItem::element(move |_, cx| {
        let dock = dock.upgrade().map(|dock| dock.read(cx));
        let tag = dock.and_then(|dock| dock.tag_of(id));
        let entry = dock.and_then(|dock| dock.list_entry(id, cx));
        let label = entry.map_or_else(|| label.clone(), SharedString::from);
        h_flex()
            .gap_2()
            .items_center()
            .when_some(tag, |el, tag| {
                el.child(tag_mark(
                    ("dock-tab-list-tag", id as usize),
                    tag,
                    cx.theme(),
                ))
            })
            .child(menu_fit::wrapped_label(label))
    })
}

/// The room the buttons ending the tab bar take: as measured, else [`dock_model::BAR_BUTTONS`].
fn trailing(measured: &Cell<f32>) -> f32 {
    match measured.get() {
        width if width > 0. => width,
        _ => dock_model::BAR_BUTTONS,
    }
}

impl Render for Dock {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_shown_log(cx);
        let theme = cx.theme().clone();
        let root = v_flex()
            .id("dock")
            .key_context(registry::DOCK)
            .track_focus(&self.focus)
            .map(|el| {
                let bind = Self::bind_actions(OnView::new(el, cx));
                match self.shown_tab() {
                    Some(_) => Self::bind_shown_tab_actions(bind).into_element(),
                    None => bind.into_element(),
                }
            })
            .size_full()
            .bg(theme.background);
        let Some(active) = self.active_tab() else {
            // The hide button keeps its place in the element tree (under `dock`), so it is the
            // same control with and without tabs.
            return root
                .relative()
                .child(self.render_empty(&theme))
                .child(
                    h_flex()
                        .absolute()
                        .top_1()
                        .right_1()
                        .child(self.render_maximize())
                        .child(self.render_hide()),
                )
                .test_support();
        };
        let content = div()
            .flex_1()
            .min_h_0()
            .child(active.view())
            .into_any_element();
        let tabs: Vec<AnyElement> = self
            .tabs
            .iter()
            .map(|tab| self.render_tab(tab, &theme, cx))
            .collect();
        let active_ix = self.tabs.iter().position(|t| Some(t.id) == self.active);
        let fit = {
            let mut strip = self.strip_state.get();
            strip.tabs = self.tabs.len();
            strip.active = active_ix;
            self.strip_state.set(strip);
            strip.fit
        };
        // The tabs are fitted while painting, when each one's width is known: only whole tabs
        // from the first shown, with the active one in view after a resize or when asked for.
        // The next frame draws the strip as wide as they are.
        let watch_width = {
            let watch = self.strip_width.clone();
            let buttons = self.bar_buttons.clone();
            let bar = self.bar.clone();
            let state = self.strip_state.clone();
            let strip = self.strip.clone();
            let dock = cx.weak_entity();
            // What this frame lays the strip out with: the offset set below matches it, so no
            // tab is drawn cut for a frame while the new fit takes its width.
            let drawn = fit;
            canvas(
                move |bounds, _, cx| {
                    bar.set(bounds);
                    let now = f32::from(bounds.size.width);
                    let before = watch.replace(now);
                    let mut now_state = state.get();
                    if before > 0. && (now - before).abs() > 0.5 {
                        now_state.reveal = now_state.active;
                    }
                    let widths: Vec<f32> = (0..now_state.tabs)
                        .map_while(|ix| strip.bounds_for_item(ix))
                        .map(|b| f32::from(b.size.width))
                        .collect();
                    // Not measured yet (a tab was just added): fitted when it is.
                    let measured = widths.len() == now_state.tabs;
                    if measured {
                        let total: f32 = widths.iter().sum();
                        if (total - now_state.widths).abs() > 0.5 {
                            // The tabs grew or shrank: the active one may now lie out of view.
                            now_state.reveal = now_state.reveal.or(now_state.active);
                            now_state.widths = total;
                        }
                    }
                    let mut redraw = now_state != state.get() || !measured;
                    if measured {
                        let fit = dock_model::strip_fit(
                            &widths,
                            now_state.first,
                            now,
                            trailing(&buttons),
                            now_state.reveal,
                        );
                        // The request stays until the tab is wholly in view of this fit.
                        let in_view = now_state.reveal.is_none_or(|tab| {
                            fit.width.is_none() || (fit.first..fit.first + fit.shown).contains(&tab)
                        });
                        if in_view {
                            now_state.reveal = None;
                        }
                        now_state.first = fit.first;
                        redraw |= fit != state.get().fit;
                        now_state.fit = fit;
                        let left = |ix: usize| {
                            strip.bounds_for_item(ix).map_or(Pixels::ZERO, |b| b.left())
                        };
                        strip.set_offset(point(left(0) - left(drawn.first), Pixels::ZERO));
                    }
                    state.set(now_state);
                    if redraw {
                        // Not while drawing (a refresh then is ignored): the dock asks for the
                        // next frame once this one is done.
                        let dock = dock.clone();
                        cx.defer(move |cx| {
                            let _ = dock.update(cx, |_, cx| cx.notify());
                        });
                    }
                },
                |_, _, _, _| {},
            )
            .absolute()
            .size_full()
        };
        let hidden = fit.hidden();
        let strip = h_flex()
            .id("dock-tabs")
            .h_full()
            .overflow_hidden()
            .track_scroll(&self.strip)
            .on_scroll(cx.listener(|dock, event: &ScrollEvent, window, cx| {
                dock.scroll_strip(event, window, cx)
            }))
            .children(tabs)
            .test_support();
        let strip = match fit.width {
            Some(width) => strip.flex_none().w(px(width)),
            None => strip.flex_1().min_w_0(),
        };
        root.child(
            h_flex()
                .h(px(TAB_BAR_HEIGHT))
                .flex_none()
                .relative()
                .bg(theme.tab_bar)
                .border_b_1()
                .border_color(theme.border)
                .child(watch_width)
                .when(hidden > 0, |bar| {
                    bar.child(self.render_hidden_edge(StripEdge::Left, fit, &theme))
                })
                .child(strip)
                .when(hidden > 0, |bar| {
                    bar.child(self.render_hidden_edge(StripEdge::Right, fit, &theme))
                        .child(self.render_hidden_count(fit))
                        .child(div().flex_1())
                })
                .child(
                    h_flex()
                        .px_1()
                        .flex_none()
                        .relative()
                        // Measures the buttons, so the strip leaves them their real room.
                        .child({
                            let buttons = self.bar_buttons.clone();
                            canvas(
                                move |bounds, _, _| buttons.set(f32::from(bounds.size.width)),
                                |_, _, _, _| {},
                            )
                            .absolute()
                            .size_full()
                        })
                        .child(self.render_tab_list())
                        .child(self.render_maximize())
                        .child(self.render_hide()),
                ),
        )
        .child(content)
        .when_some(self.tab_menu.as_ref(), |el, (menu, _)| {
            let bar = self.bar.get();
            el.child(deferred(
                anchored()
                    .anchor(Anchor::TopRight)
                    .position(point(bar.right(), bar.bottom()))
                    .snap_to_window_with_margin(px(8.))
                    .child(menu.clone()),
            ))
        })
        .test_support()
    }
}

#[cfg(any(test, feature = "automation"))]
#[path = "dock_state.rs"]
mod state;

#[cfg(test)]
mod tests {
    use super::{DEFAULT_HEIGHT, MIN_HEIGHT, Strip, StripEdge, dock_height, dock_model};
    use crate::ui::registry::{Scope, tests::assert_binds_scope};

    fn step_strip(widths: &[f32], first: usize, edge: StripEdge) -> dock_model::StripFit {
        let buttons = dock_model::BAR_BUTTONS;
        let bar = 380. + dock_model::STRIP_CONTROLS + buttons;
        let mut strip = Strip {
            first,
            tabs: widths.len(),
            fit: dock_model::strip_fit(widths, first, bar, buttons, None),
            ..Strip::default()
        };
        strip.step(edge);
        dock_model::strip_fit(widths, strip.first, bar, buttons, strip.reveal)
    }

    #[test]
    fn the_right_chevron_reveals_a_wider_hidden_tab_in_one_step() {
        let widths = [120., 120., 120., 280.];
        let right = step_strip(&widths, 0, StripEdge::Right);
        assert_eq!((right.first, right.shown, right.width), (3, 1, Some(280.)));
        let left = step_strip(&widths, right.first, StripEdge::Left);
        assert_eq!(left.first, 2);
    }

    #[test]
    fn equal_width_tabs_move_one_per_click() {
        let widths = [120.; 5];
        let right = step_strip(&widths, 0, StripEdge::Right);
        assert_eq!((right.first, right.shown), (1, 3));
        let left = step_strip(&widths, right.first, StripEdge::Left);
        assert_eq!((left.first, left.shown), (0, 3));
    }

    #[test]
    fn every_dock_action_is_bound() {
        assert_binds_scope(Scope::Dock, |names| {
            super::Dock::bind_shown_tab_actions(super::Dock::bind_actions(names))
        });
    }

    // covers UP-42: the dock keeps a usable height and leaves the main area room.
    #[test]
    fn the_dock_height_stays_within_its_limits() {
        assert_eq!(dock_height(None, 800., false), DEFAULT_HEIGHT);
        assert_eq!(dock_height(Some(400), 800., false), 400.);
        assert_eq!(dock_height(Some(50), 800., false), MIN_HEIGHT);
        // A short window: the main area keeps its room, down to the dock's minimum.
        assert_eq!(dock_height(Some(700), 800., false), 520.);
        assert_eq!(dock_height(None, 420., false), 140.);
        assert_eq!(dock_height(Some(700), 200., false), MIN_HEIGHT);
        // A two-row header keeps room for one more line, with the same lower limit.
        assert_eq!(dock_height(Some(700), 480., false), 200.);
        assert_eq!(dock_height(Some(700), 480., true), 184.);
        assert_eq!(dock_height(Some(184), 480., true), 184.);
        assert_eq!(dock_height(Some(700), 200., true), MIN_HEIGHT);
    }
}
