//! The main window: the cluster sidebar, the active cluster's navigation, and the main area
//! with a header (breadcrumb, namespace filter, watch mode), the resource list, and the detail
//! pane, above the bottom dock (log tabs, which outlive cluster switches).

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;

use flint_core::redact::safe_error_summary;
use flint_core::settings::{PaneWidths, State, TrustState};
use flint_core::{
    ClusterId, ClusterSummary, ConnectionState, KindId, NavEntry, Protection, SyncState, WatchMode,
};
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::base::actions::Cancel;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Escape, Input, InputEvent, InputState};
use gpui_kit::component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::resizable::{HandleEdge, resize_handle};
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, StyledExt as _, Theme,
    ThemeMode, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::action_log::ActionLogView;
use super::alert_center::AlertGoal;
use super::alert_center::menu::{
    Choices as AlertChoices, Scope as AlertScope, render_button as render_alerts_button,
};
use super::closing;
use super::cluster_tag;
use super::clusters::{
    ClustersModel, Coverage, CoverageView as _, ProblemBadge, SidebarStatus, cluster_tooltip,
    connection_stopped, state_label,
};
use super::confirm::{self, DialogText};
use super::connection_progress;
use super::dashboard::{DashboardEvent, DashboardView, HistoryRange};
use super::detail::{
    DetailEvent, DetailTab, DetailView, ObjectRef, Opening, TakeFocus, protected_reason, refused,
};
use super::dock::{self, Dock, DockEvent, DockItem as _, DockTab, TabKey};
use super::dock_model::{self, LiveBadge, LiveSessions, TabCluster, confirmed_servers};
use super::external_secrets::ExternalSecretsView;
use super::focus::{RevealBlocks, Reveals, cycle_focus_within, release_unfocused_input};
use super::icons::FlintIcon;
use super::keep_watching;
use super::list::combined::SelectCombinedRow;
use super::list::{ListEvent, Remembered, ResourceList};
use super::log_view::{LogRequest, LogView};
use super::nav::{NavEvent, NavPanel};
use super::notice::{ServerMove, ServerMoves, notice};
use super::palette::CommandPalette;
use super::recordings::RecordingsView;
use super::registry::{
    self, AddNamespace, BackToList, CancelYamlEdit, CopyKubeconfigPath, DefaultWatchAllKinds,
    DefaultWatchOpenViewsOnly, DisconnectCluster, EditYaml, FocusFilter, GoToYamlProblem,
    LockCluster, NextYamlProblem, OnView, OpenClusterOverview, OpenExternalSecrets, OpenObject,
    OpenView, PreviousYamlProblem, RenameCluster, RetryConnection, SelectCluster, SelectRow,
    ShowAllNamespaces, ShowHelmReleases, ShowOverview, ShowRowMenu, ShowSettingsSection, ShowYaml,
    ToggleKeepWatching, ToggleNamespace, TrustCluster, UnlockCluster, UntrustCluster,
    UseDefaultWatchMode, WatchAllKinds, WatchOpenViewsOnly,
};
use super::registry::{
    KeepWatchingCluster, KeepWatchingForSession, ShowClusterSessions, StopWatchingCluster,
    StopWatchingForSession, UseSavedKeepWatching,
};
use super::resource_actions;
use super::row_menu;
use super::startup::StartupView;
use super::terminal_model::ShellRequest;
use super::terminal_view::{RestartBlocked, TerminalView};
use super::theme;
use super::tooltip_text::{SHOW_DELAY, cap_width};
use super::ui_state::{self, UiState};
use super::watch_gaps::SettingsProblem;
use super::write_confirm;
use flint_core::display::{self, ClusterNames};
use flint_core::keep_watching::{BackgroundSignIn, KeepWatchView, KeepWatching};
use flint_core::settings::ClusterTag;

/// The height of the main area's header and the list's toolbar.
pub const HEADER_HEIGHT: f32 = 32.;

/// Below this main area width the header puts its access mode, namespace and watch controls on a
/// second row, in their short forms. Fixed, so the layout does not change with label lengths
/// while resizing: it holds the padding, Back, the longest labels of the three, and a shortened
/// context name.
const HEADER_ONE_ROW_MIN_WIDTH: f32 = 640.;

/// Width of the cluster sidebar when it shows only status markers.
const COLLAPSED_SIDEBAR_WIDTH: f32 = 36.;

/// Default width of the cluster sidebar.
pub(in crate::ui) const DEFAULT_SIDEBAR_WIDTH: f32 = 200.;

/// The panes the user can resize by dragging their edge, with default and limit widths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pane {
    Clusters,
    Navigation,
    Detail,
}

impl From<registry::PaneName> for Pane {
    fn from(name: registry::PaneName) -> Self {
        match name {
            registry::PaneName::Clusters => Self::Clusters,
            registry::PaneName::Navigation => Self::Navigation,
            registry::PaneName::Detail => Self::Detail,
        }
    }
}

impl Pane {
    /// The shown width of a collapsed pane, if it is collapsed.
    fn collapsed_width(self, panes: &PaneWidths) -> Option<f32> {
        match self {
            Pane::Clusters if panes.clusters_collapsed => Some(COLLAPSED_SIDEBAR_WIDTH),
            Pane::Navigation if panes.navigation_collapsed => Some(0.),
            _ => None,
        }
    }

    fn default_width(self) -> f32 {
        match self {
            Pane::Clusters => DEFAULT_SIDEBAR_WIDTH,
            Pane::Navigation => 220.,
            Pane::Detail => 460.,
        }
    }

    fn limits(self) -> (f32, f32) {
        match self {
            Pane::Clusters => (140., 420.),
            Pane::Navigation => (150., 420.),
            Pane::Detail => (300., 1600.),
        }
    }

    /// The width before accounting for the available space in the window.
    fn shown_width(self, panes: &PaneWidths) -> f32 {
        if let Some(width) = self.collapsed_width(panes) {
            return width;
        }
        let saved = match self {
            Pane::Clusters => panes.clusters,
            Pane::Navigation => panes.navigation,
            Pane::Detail => panes.detail,
        };
        let (min, max) = self.limits();
        saved.map_or(self.default_width(), |w| (w as f32).clamp(min, max))
    }

    fn set(self, panes: &mut PaneWidths, width: f32) {
        let (min, max) = self.limits();
        let width = Some(width.clamp(min, max).round() as u32);
        match self {
            Pane::Clusters => panes.clusters = width,
            Pane::Navigation => panes.navigation = width,
            Pane::Detail => panes.detail = width,
        }
    }
}

/// What a pane-edge drag carries.
#[derive(Debug, Clone, Copy)]
struct PaneDrag(Pane);

impl Render for PaneDrag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Empty
    }
}

/// What a drag of the dock's top edge carries.
#[derive(Debug, Clone, Copy)]
struct DockDrag;

impl Render for DockDrag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Empty
    }
}

/// The list keeps at least this much room when the detail pane is dragged wider.
/// 360 px fits Name, Namespace and a status column of a pods list.
const MIN_LIST_WIDTH: f32 = 360.;
/// The shown pane widths, including any collapsed panes.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Layout {
    clusters: f32,
    navigation: f32,
    detail: f32,
}

/// Lays out the pane widths using the saved sizes and collapse flags. To leave the list its
/// [`MIN_LIST_WIDTH`], the detail gives way first, then expanded navigation, then the expanded
/// sidebar, each down to its minimum.
fn layout(panes: &PaneWidths, window_width: f32, nav_shown: bool, detail_open: bool) -> Layout {
    let mut widths = Layout {
        clusters: Pane::Clusters.shown_width(panes),
        navigation: if nav_shown {
            Pane::Navigation.shown_width(panes)
        } else {
            0.
        },
        detail: if detail_open {
            Pane::Detail.shown_width(panes)
        } else {
            0.
        },
    };
    let mut over =
        widths.clusters + widths.navigation + widths.detail + MIN_LIST_WIDTH - window_width;
    let mut give = |width: &mut f32, min: f32| {
        let taken = over.clamp(0., (*width - min).max(0.));
        *width -= taken;
        over -= taken;
    };
    if detail_open {
        give(&mut widths.detail, Pane::Detail.limits().0);
    }
    if nav_shown {
        give(&mut widths.navigation, Pane::Navigation.limits().0);
    }
    give(&mut widths.clusters, Pane::Clusters.limits().0);
    widths
}

/// The smallest window the layout works at (width, height).
pub(in crate::ui) const MIN_WINDOW_SIZE: (f32, f32) = (760., 480.);

/// The narrowest list worth showing beside the detail pane: the same room the layout keeps for it
/// ([`MIN_LIST_WIDTH`]), so a window that splits never squeezes the list's status columns away.
const MIN_SPLIT_LIST_WIDTH: f32 = MIN_LIST_WIDTH;

/// Whether a window this wide is too narrow for the list and the detail side by side, with every
/// side pane at its minimum.
fn too_narrow_for_split(panes: &PaneWidths, window_width: f32, nav_shown: bool) -> bool {
    let min_width = |pane: Pane| {
        pane.collapsed_width(panes)
            .unwrap_or_else(|| pane.limits().0)
    };
    let navigation = if nav_shown {
        min_width(Pane::Navigation)
    } else {
        0.
    };
    let side_panes = min_width(Pane::Clusters) + navigation + min_width(Pane::Detail);
    window_width < side_panes + MIN_SPLIT_LIST_WIDTH
}

/// What the main area shows of the list and the open detail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MainPanes {
    /// Side by side, or the list alone with no detail open.
    Split,
    /// A narrow window, on the detail.
    DetailAlone,
    /// A narrow window, gone Back to the list; the detail stays open behind it.
    ListAlone,
}

/// Pane changes are written to `state.toml` once they have paused this long.
const PANE_SAVE_DELAY: Duration = Duration::from_millis(400);

/// How long pane changes pause before they are saved: [`PANE_SAVE_DELAY`], or the test harness's.
/// The tab binding ([`TabCluster::bound_to`]) of a session bound to `read_on`: never `0`, which
/// is an unbound tab's.
fn read_binding(read_on: &flint_core::handle::ReadOn) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (&read_on.server, read_on.definition, read_on.fingerprint).hash(&mut hasher);
    hasher.finish().max(1)
}

fn pane_save_delay() -> Duration {
    #[cfg(feature = "automation")]
    if let Some(ms) = std::env::var(super::automation::PANE_SAVE_DELAY_ENV)
        .ok()
        .and_then(|v| v.parse().ok())
    {
        return Duration::from_millis(ms);
    }
    PANE_SAVE_DELAY
}

/// The most characters the namespace filter's button shows: a longer name ends in an ellipsis.
const NAMESPACE_LABEL_MAX_CHARS: usize = 18;

/// The key context entry holding a namespace row's index in the picker's list.
const NAMESPACE_ROW: &str = "namespace_row";

/// Padding around each row of the picker's scrolling list, which clips: the focus ring is painted
/// this far outside a checkbox. On the row, so scrolling a row into view brings its ring too.
const NAMESPACE_RING_ROOM: gpui_kit::Pixels = px(3.);

/// How focus comes back after a dialog closed the namespace picker.
#[derive(Clone, Copy)]
enum PickerDialogFocus {
    /// Nothing to do.
    Settled,
    /// The dialog is up; focus moves to the picker's button when it goes.
    DialogOpen,
    /// The dialog has gone and may still hand focus back to a picker control, now hidden.
    Restoring,
}

pub(super) use sets::SettingsDir;

pub struct Workspace {
    model: Entity<ClustersModel>,
    /// `FLINT_APPEARANCE`, a development aid that wins over the setting.
    forced_appearance: Option<ThemeMode>,
    /// The appearance last forced on the native window chrome (`Some(None)`: following macOS),
    /// so it is set only when it changes.
    chrome: Option<Option<WindowAppearance>>,
    ui_state: UiState,
    nav: Entity<NavPanel>,
    /// The cluster the main area shows: the active one.
    cluster: Option<ClusterId>,
    /// The generation of `cluster`'s slot the views are of: a new one (the context started over
    /// in the core, re-pointed or back after being removed) closes them, as a switch does, so
    /// nothing is restored from the old catalog (#255).
    generation: Option<u64>,
    list: Option<Entity<ResourceList>>,
    problem_feed: problems::ProblemFeed,
    detail: Option<Entity<DetailView>>,
    /// The active cluster's overview, in place of a list.
    dashboard: Option<(Entity<DashboardView>, Subscription)>,
    /// What the overview last showed, while it is closed: drawn at once when it opens again.
    last_overview: Option<super::dashboard::LastOverview>,
    /// The history range last chosen on the cluster overview.
    dashboard_range: HistoryRange,
    /// The active cluster's External Secrets screen, in place of a list.
    external_secrets: Option<Entity<ExternalSecretsView>>,
    /// The refreshes behind a store that are running.
    store_refreshes: Vec<es_refresh::StoreRun>,
    /// The Recordings screen, over the main area while it is open.
    recordings: Option<Entity<RecordingsView>>,
    /// The active cluster when the Recordings screen opened: another one closes it.
    recordings_over: Option<ClusterId>,
    /// The Action Log screen, over the main area while it is open.
    action_log: Option<Entity<ActionLogView>>,
    /// The active cluster when the Action Log screen opened: another one closes it.
    action_log_over: Option<ClusterId>,
    /// The sidebar's choice of clusters, saved sets and the running set's combined list.
    sets: sets::ClusterSets,
    /// The Settings view and its draft, which outlives leaving it.
    settings_page: super::settings_view::SettingsPage,
    /// The fleet home screen.
    home: home_entry::HomePage,
    /// The window is too narrow for the list and the detail side by side, as of the last draw.
    narrow: bool,
    /// The main header shows two rows, as of the last draw: the dock leaves it more room.
    two_row_header: bool,
    /// The active context's last move to another API server, for the main area's notice.
    server_moves: ServerMoves,
    /// In a narrow window, the list is in front of the open detail.
    list_in_front: bool,
    /// A right button went down since the last draw: the row it selects stays on show, as it
    /// hosts the context menu.
    right_press: bool,
    /// A right-click selected a row whose detail has not opened yet: the list stays in front
    /// when it does.
    menu_row_pending: bool,
    /// A right-click made the last selection: its open menu keeps the detail from taking room.
    right_selected: bool,
    /// The detail pane, when it outlived its list to keep an edit.
    held_edit: Option<unapplied::HeldEdit>,
    /// What last had focus in the list or the detail with no dialog open, and the layout that
    /// hides it: a dialog gives focus back to it, though it may have been hidden meanwhile.
    pane_focus: Option<(WeakFocusHandle, MainPanes)>,
    /// The bottom dock. It does not change with the active cluster.
    dock: Entity<Dock>,
    /// The visible dock fills the main column until restored or hidden.
    dock_maximized: bool,
    /// The command palette (or the resource switcher), while it is open.
    palette: Option<(Entity<CommandPalette>, Subscription)>,
    /// Reads the objects in memory for the resource switcher.
    _switcher: Task<()>,
    /// What the open switcher was built from, to list anew when it changes.
    switcher_key: Option<keys::SwitcherKey>,
    /// The cluster sidebar's own focus, for its keys (UP-33).
    sidebar_focus: FocusHandle,
    /// Scrolls the cluster rows, so the keyboard cursor's row is brought into view.
    sidebar_scroll: ScrollHandle,
    /// Focusable rows inside `cluster-list`, revealed when Tab or Shift-Tab lands inside one.
    sidebar_blocks: RevealBlocks,
    /// The sidebar's keyboard cursor, once the arrows (or a click) moved it
    /// ([`Workspace::sidebar_cursor`]).
    sidebar_cursor: Option<String>,
    cluster_filter: Entity<InputState>,
    /// The places shown before on the active cluster, for Go Back.
    history: keys::History,
    /// Namespace names of the active cluster, for the namespace filter.
    namespaces: Vec<String>,
    /// Whether the user may list namespaces (`Failed` when not), for the namespace filter.
    namespaces_state: SyncState,
    /// Types a namespace into the filter (for users who may not list namespaces).
    namespace_input: Entity<InputState>,
    /// Whether the namespace filter's popover is open: held here, so opening the palette can
    /// close it wherever focus is.
    namespace_popover_open: bool,
    /// The namespace picker's content, which holds its keys.
    namespace_picker_focus: FocusHandle,
    /// The namespace filter's button, where focus returns when the picker closes.
    namespace_button_focus: FocusHandle,
    /// Where focus stands after a dialog closed the picker.
    namespace_focus_after_dialog: PickerDialogFocus,
    /// The picker's list of namespaces, scrolled to keep the focused row in view.
    namespace_list_scroll: ScrollHandle,
    /// Pane sizes and which side panes are collapsed.
    panes: PaneWidths,
    /// `FLINT_VIEW`, until it has been opened.
    startup_view: Option<StartupView>,
    /// Open the next detail view on its YAML tab (`FLINT_VIEW=…#yaml`).
    startup_yaml: bool,
    /// Open the next detail view's pod logs (`FLINT_VIEW=…#logs`).
    startup_logs: bool,
    /// Why the last Logs or Shell did not open, shown over the dock until the next one does,
    /// the selection, list or cluster changes, or [`ACTION_ERROR_SHOWN`] has passed.
    action_error: Option<String>,
    /// The reason stays for all of [`ACTION_ERROR_SHOWN`]: it is about the cluster changing, so
    /// that change, and the list reopening after it, must not take it away.
    action_error_held: bool,
    _action_error: Task<()>,
    /// The searched kubeconfig path last copied from the sidebar (its button says "Copied"), and
    /// the timer that takes the mark away.
    pub(super) copied_path: Option<PathBuf>,
    pub(super) _copied_path: Task<()>,
    /// Record and Stop Recording: the recordings running, and the starts on their way.
    pub(super) recording_actions: recording::RecordingActions,
    /// The name last copied from a row's menu, shown as "Copied" for a moment.
    pub(super) copied_name: Option<String>,
    /// Another line said for a moment in the same place.
    pub(super) note: Option<String>,
    pub(super) _copied_name: Task<()>,
    /// The menu of a problem row on Home or the set dashboard, named by the row's element id.
    pub(super) problem_menus: super::row_menu::RowMenus<String>,
    /// The problem rows drawn while that menu is open, so it closes once its row is gone.
    pub(super) problem_rows_drawn: Option<Vec<String>>,
    /// What the open problem row menu's row was read on when it opened.
    pub(super) problem_menu_read: Option<super::dashboard::cross_cluster::RowRead>,
    /// Lists the pods Show Pods opens a list of.
    pub(super) _show_pods: Task<()>,
    /// The review a resource action is waiting for.
    _write_review: Task<()>,
    /// This window's fleet run and its report, until dismissed or replaced (#1066).
    pub(super) fleet_run: Option<super::fleet_view::FleetRun>,
    /// The last write of `state.toml`; the next one waits for it, so writes land in order.
    saving: Option<Task<()>>,
    /// Writes the pane state once changes pause.
    _save_panes: Task<()>,
    /// Focused when nothing inside is, so keys and registered actions reach the workspace. It is
    /// tracked by an element nothing can click, so clicks elsewhere keep focus where it was.
    focus: FocusHandle,
    /// The home screen's scope, so Up and Down move between its links.
    home_focus: FocusHandle,
    /// The stack of write notices and followed rollouts over the dock.
    write_stack_focus: FocusHandle,
    /// Around the overview's background sign-in switch, so Tab reaches it.
    sign_in_focus: FocusHandle,
    /// The cluster set view's block that stands in for its list when no member has rows.
    set_members_focus: FocusHandle,
    _namespaces: Task<()>,
    _tick: Task<()>,
    _list_subscriptions: Vec<Subscription>,
    _detail_subscriptions: Vec<Subscription>,
    _subscriptions: Vec<Subscription>,
    /// Draws the window again when a forward changes ([`Workspace::open_forwards`]).
    _forwards: Option<Subscription>,
    /// Around the controls of the failed forwards' notice, for Tab.
    forward_notice_focus: FocusHandle,
}

impl Workspace {
    pub fn new(
        model: Entity<ClustersModel>,
        ui_state: UiState,
        startup_view: Option<StartupView>,
        forced_appearance: Option<ThemeMode>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // Flint Light or Flint Dark, per the `appearance` setting, following macOS live when it
        // is `system`, and re-applied whenever the settings change.
        // A set's members can change while a comparison of it is open.
        cx.observe_self(Self::sync_compare_members).detach();
        let appearance = cx.observe_window_appearance(window, |this, window, cx| {
            this.show_appearance(window, cx);
        });
        let activation = cx.observe_window_activation(window, |this, window, cx| {
            this.on_window_activation(window, cx);
        });
        let observe = cx.observe_in(&model, window, |this, _, window, cx| {
            this.show_appearance(window, cx);
            this.sync(window, cx);
            this.follow_problem_connections(cx);
            this.offer_auto_record(window, cx);
            cx.notify();
        });
        let nav = cx.new(NavPanel::new);
        // Enter on a kind in the navigation opens it, as a click on it does.
        let on_nav = cx.subscribe_in(&nav, window, |this, _, event, window, cx| match event {
            NavEvent::Open(kind) => {
                let open = OpenView {
                    kind: kind.to_string(),
                    ..Default::default()
                };
                this.open_view(&open, window, cx);
            }
            NavEvent::OpenOverview => this.open_overview(window, cx),
            NavEvent::OpenExternalSecrets => this.open_external_secrets(window, cx),
            NavEvent::MoreToggled { cluster, expanded } => {
                let save = this.ui_state.set_nav_more(cluster, expanded.clone());
                this.persist(save, cx);
            }
        });
        // Quitting right after a pane change still saves state.toml.
        let on_quit = cx.on_app_quit(|this: &mut Self, cx| {
            let panes_save = this.ui_state.set_panes(this.panes);
            let looked_save = this.finish_last_looked_for_save(cx);
            let save = looked_save.or(panes_save);
            let pending = this.saving.take();
            let flush = super::quit_flush::QuitFlush::join(cx);
            async move {
                if let Some(pending) = pending {
                    pending.await;
                }
                if let Some(save) = save {
                    ui_state::save(save);
                }
                // A failed save logs a warning: it must reach the file before the process ends.
                flush.finish().await;
            }
        });
        // Closing the last window drops the workspace (and with it the 400 ms pane save and the
        // quit hook above) before the app quits, so the window's release saves what is pending.
        let on_release = cx.on_release(|this: &mut Self, cx| {
            let panes_save = this.ui_state.set_panes(this.panes);
            let looked_save = this.finish_last_looked_for_save(cx);
            let changed = looked_save.or(panes_save);
            let pending = this.saving.take().is_some();
            if let Some(save) = changed.or_else(|| pending.then(|| this.ui_state.snapshot())) {
                ui_state::save(save);
            }
        });
        let cluster_filter = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Filter clusters")
                .clean_on_escape()
        });
        let on_cluster_filter = cx.subscribe(&cluster_filter, |_, _, event, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        let namespace_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Add a namespace by name…"));
        let on_namespace_input = cx.subscribe_in(
            &namespace_input,
            window,
            |this, input, event, window, cx| {
                // Enter runs AddNamespace's handler (this listener holds the workspace, so it
                // cannot go through the registry's guards, which read it).
                if let InputEvent::PressEnter { .. } = event {
                    let namespace = input.read(cx).value().to_string();
                    this.add_namespace(&AddNamespace { namespace }, window, cx);
                    input.update(cx, |input, cx| input.set_value("", window, cx));
                }
            },
        );
        // Refresh the watch states shared by the navigation and the cluster sidebar.
        let tick = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let alive = this.update(cx, |this, cx| {
                    this.refresh_problems(cx);
                    this.refresh_folding(cx);
                    this.refresh_set_use(cx);
                    let Some(cluster) = this.cluster.clone() else {
                        return;
                    };
                    // The elapsed time and the retry countdown.
                    if this.model.read(cx).can_cancel_connection() {
                        cx.notify();
                    }
                    let core = this.model.read(cx).core();
                    let states = core.sync_states(&cluster);
                    let counts = if this.nav.read(cx).folding() {
                        core.object_counts(&cluster)
                    } else {
                        Vec::new()
                    };
                    if this
                        .nav
                        .update(cx, |nav, cx| nav.set_states(states, counts, cx))
                    {
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        });
        let dock = cx.new(Dock::new);
        let on_dock = cx.subscribe_in(&dock, window, |this, _, event, window, cx| match event {
            DockEvent::VisibilityChanged {
                visible,
                lost_focus,
            } => {
                if !visible {
                    this.dock_maximized = false;
                }
                if *lost_focus {
                    this.recover_focus(window, cx);
                }
                cx.notify();
            }
            DockEvent::Restart(id) => this.restart_tab(*id, window, cx),
        });
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        // Focus left with a closed view (a cluster switch drops the list): take it back, so keys
        // and registered actions still reach the workspace.
        let on_focus_lost =
            cx.on_focus_lost(window, |this, window, cx| this.recover_focus(window, cx));
        let guards = Self::recordings_guards(Self::settings_guards(Self::set_guards(
            Self::guards(cx.entity().downgrade()),
        )));
        let guards = Self::action_log_guards(guards)
            .when::<OpenClusterOverview>(|ws, _| ws.cluster.is_some() || ws.sets.is_open())
            .when::<OpenExternalSecrets>(|ws, cx| ws.can_open_external_secrets(cx));
        registry::install(focus.clone(), guards, cx);
        let cluster_sets = sets::ClusterSets::new(window, cx);
        // The window's close button asks first while a session would end, as Close Window does.
        closing::guard_close_button(window, cx);
        let mut this = Self {
            model,
            focus,
            forced_appearance,
            chrome: None,
            panes: ui_state.panes(),
            ui_state,
            nav,
            cluster: None,
            generation: None,
            list: None,
            problem_feed: Default::default(),
            detail: None,
            dashboard: None,
            last_overview: None,
            dashboard_range: HistoryRange::default(),
            external_secrets: None,
            store_refreshes: Vec::new(),
            recordings: None,
            recordings_over: None,
            action_log: None,
            action_log_over: None,
            sets: cluster_sets,
            settings_page: super::settings_view::SettingsPage::new(cx),
            home: Default::default(),
            narrow: false,
            two_row_header: false,
            server_moves: ServerMoves::default(),
            list_in_front: false,
            right_press: false,
            menu_row_pending: false,
            right_selected: false,
            held_edit: None,
            pane_focus: None,
            dock,
            dock_maximized: false,
            palette: None,
            _switcher: Task::ready(()),
            switcher_key: None,
            home_focus: cx.focus_handle(),
            write_stack_focus: cx.focus_handle(),
            sign_in_focus: cx.focus_handle(),
            set_members_focus: cx.focus_handle(),
            sidebar_focus: cx.focus_handle(),
            sidebar_cursor: None,
            cluster_filter,
            sidebar_scroll: ScrollHandle::new(),
            sidebar_blocks: RevealBlocks::default(),
            history: keys::History::default(),
            namespaces: Vec::new(),
            namespaces_state: SyncState::Idle,
            namespace_input,
            namespace_popover_open: false,
            namespace_picker_focus: cx.focus_handle(),
            namespace_button_focus: cx.focus_handle(),
            namespace_focus_after_dialog: PickerDialogFocus::Settled,
            namespace_list_scroll: ScrollHandle::new(),
            startup_yaml: startup_view.as_ref().is_some_and(|v| v.yaml),
            startup_logs: startup_view.as_ref().is_some_and(|v| v.logs),
            action_error: None,
            action_error_held: false,
            _action_error: Task::ready(()),
            copied_path: None,
            _copied_path: Task::ready(()),
            recording_actions: Default::default(),
            copied_name: None,
            note: None,
            _copied_name: Task::ready(()),
            problem_menus: Default::default(),
            problem_rows_drawn: None,
            problem_menu_read: None,
            _show_pods: Task::ready(()),
            _write_review: Task::ready(()),
            fleet_run: None,
            startup_view,
            saving: None,
            _save_panes: Task::ready(()),
            _namespaces: Task::ready(()),
            _tick: tick,
            _list_subscriptions: Vec::new(),
            _detail_subscriptions: Vec::new(),
            _forwards: None,
            forward_notice_focus: cx.focus_handle(),
            _subscriptions: vec![
                // A write that starts or ends, in any window, changes what the menu offers.
                cx.observe_global::<resource_actions::RunningWrites>(|_, cx| cx.notify()),
                observe,
                appearance,
                activation,
                on_namespace_input,
                on_cluster_filter,
                on_quit,
                on_release,
                on_focus_lost,
                on_dock,
                on_nav,
            ],
        };
        this.show_appearance(window, cx);
        this.init_home_last_looked(window);
        this.load_saved_sets(cx);
        this.watch_home_feeds(cx);
        this.follow_running_recordings(cx);
        if let Some(alerts) = cx.try_global::<super::alert_center::Alerts>() {
            let center = alerts.0.clone();
            this._subscriptions
                .push(cx.observe_in(&center, window, |this, _, window, cx| {
                    this.home.recordings_dirty = true;
                    this.show_alert_overview(false, window, cx);
                    cx.notify();
                }));
        }
        this
    }

    /// The badge of a sidebar cluster for the shells, log streams and port forwards open on
    /// it: its text and tooltip ([`super::dock_model::live_badge`]).
    fn live_badge(&self, cluster: &str, cx: &App) -> Option<LiveBadge> {
        let dock = self.dock.read(cx);
        // Forwards of the server the context is on now: one it has left keeps its own group in
        // the panel, and says nothing of this cluster.
        let now = TabCluster::new(cluster, self.shown_server(cluster, cx).as_deref());
        super::dock_model::live_badge(
            dock.open_sessions_on(cluster, cx),
            dock.forward_counts_on(&now, cx),
            self.forwards_stay(cluster, cx),
        )
    }

    /// The sessions closing this window would end: the dock's shells and following log tabs.
    pub fn live_sessions(&self, cx: &App) -> LiveSessions {
        self.dock.read(cx).live_sessions(cx)
    }

    /// Shows the theme the `appearance` setting, macOS and `FLINT_APPEARANCE` call for, and
    /// makes the native window chrome (titlebar, border) match it.
    fn show_appearance(&mut self, window: &Window, cx: &mut App) {
        let setting = self.model.read(cx).settings.appearance;
        // Clear a forced chrome appearance before reading the window's: while one is forced,
        // the window reports it instead of macOS's.
        let chrome = theme::chrome(setting, self.forced_appearance);
        if self.chrome != Some(chrome) {
            self.chrome = Some(chrome);
            cx.set_window_appearance(chrome);
        }
        let mode = theme::resolve(setting, self.forced_appearance, window.appearance());
        theme::show(mode, cx);
    }

    /// Writes `state.toml` off the UI thread, after any write still running.
    fn persist(&mut self, save: Option<(PathBuf, State)>, cx: &mut Context<Self>) {
        let Some(save) = save else {
            return;
        };
        let previous = self.saving.take();
        self.saving = Some(cx.background_spawn(async move {
            if let Some(previous) = previous {
                previous.await;
            }
            ui_state::save(save);
        }));
    }

    /// Connects (and discovers) the active cluster again after a failure.
    fn retry(&mut self, cx: &mut Context<Self>) {
        if let Some(cluster) = self.cluster.clone() {
            self.model.update(cx, |m, _| m.activate(cluster));
        }
    }

    /// Follows a pane-edge drag, and saves the widths once it pauses.
    fn drag_pane(&mut self, pane: Pane, x: f32, window_width: f32, cx: &mut Context<Self>) {
        // Measured from the panes as shown, which a narrow window may have shrunk.
        let shown = self.layout(window_width, cx);
        let width = match pane {
            Pane::Clusters => x,
            Pane::Navigation => x - shown.clusters,
            Pane::Detail => window_width - x,
        };
        self.resize_pane(pane, width, window_width, cx);
    }

    /// Sets a pane's width within its limits, measured against the panes as shown (the detail
    /// pane leaves the list [`MIN_LIST_WIDTH`]), and saves the widths once changes pause.
    /// Dragging and `SetPaneWidth` both end here.
    fn resize_pane(&mut self, pane: Pane, width: f32, window_width: f32, cx: &mut Context<Self>) {
        if pane.collapsed_width(&self.panes).is_some() {
            return;
        }
        let shown = self.layout(window_width, cx);
        let width = match pane {
            Pane::Detail => {
                width.min(window_width - shown.clusters - shown.navigation - MIN_LIST_WIDTH)
            }
            _ => width,
        };
        let before = self.panes;
        pane.set(&mut self.panes, width);
        // A drag that a narrow window keeps from moving the divider changes nothing on screen;
        // saving it would replace the preference the user gets back in a wider window.
        if self.panes == before || self.layout(window_width, cx) == shown {
            self.panes = before;
            return;
        }
        cx.notify();
        self.save_panes_later(cx);
    }

    /// Saves pane sizes and collapse state once changes pause for [`PANE_SAVE_DELAY`].
    fn save_panes_later(&mut self, cx: &mut Context<Self>) {
        let panes = self.panes;
        self._save_panes = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(pane_save_delay()).await;
            let _ = this.update(cx, |this, cx| {
                let save = this.ui_state.set_panes(panes);
                this.persist(save, cx);
            });
        });
    }

    /// The detail pane, showing the selected row, if one is open.
    pub(in crate::ui) fn detail_view(&self) -> Option<Entity<DetailView>> {
        self.detail.clone()
    }

    /// The dock's height as shown in a window `window_height` tall.
    pub(in crate::ui) fn dock_height(&self, window_height: f32) -> f32 {
        if self.dock_maximized {
            window_height
        } else {
            dock::dock_height(self.panes.dock, window_height, self.two_row_header)
        }
    }

    /// Sets the dock's height within its limits and saves it once changes pause. Dragging its
    /// edge and `SetDockHeight` both end here.
    fn resize_dock(&mut self, height: f32, window_height: f32, cx: &mut Context<Self>) {
        if self.dock_maximized {
            return;
        }
        let shown = self.dock_height(window_height);
        let height = dock::dock_height(
            Some(height.max(0.).round() as u32),
            window_height,
            self.two_row_header,
        );
        if height == shown {
            return;
        }
        self.panes.dock = Some(height as u32);
        cx.notify();
        self.save_panes_later(cx);
    }

    /// Opens (or shows) the log tab for `request` in the dock, focusing it if `focus`.
    /// Refused, saying why, while its cluster is not connected.
    pub(in crate::ui) fn open_logs(
        &mut self,
        request: LogRequest,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(reason) = self.sessions_blocked(&request.cluster, cx) {
            let opening = if request.previous {
                Opening::PreviousLogs
            } else {
                Opening::Logs
            };
            self.refuse(refused(opening, &reason), cx);
            return;
        }
        let member = match self.session_member(&request.cluster, cx) {
            Ok(member) => member,
            Err(why) => {
                let opening = if request.previous {
                    Opening::PreviousLogs
                } else {
                    Opening::Logs
                };
                self.refuse(refused(opening, &why), cx);
                return;
            }
        };
        let server = match &member {
            Some(member) => Some(member.server().to_owned()),
            None => self.shown_server(&request.cluster, cx),
        };
        self.open_logs_bound(request, member, server, focus, window, cx);
    }

    /// As [`Self::open_logs_read`], of the pod with the uid `opened_on` names only.
    pub(in crate::ui) fn open_pod_logs_read(
        &mut self,
        cluster: String,
        target: flint_core::LogTarget,
        member: Option<flint_core::handle::AdmittedMember>,
        opened_on: (flint_core::handle::ReadOn, String),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use std::hash::{Hash, Hasher};
        let core = self.session_core(member.as_ref(), cx);
        let mut binding = std::collections::hash_map::DefaultHasher::new();
        (read_binding(&opened_on.0), &opened_on.1).hash(&mut binding);
        let request = LogRequest {
            cluster,
            subject: flint_core::LogSubject::Pod(target.clone()),
            previous: false,
        };
        self.open_log_tab(
            request,
            member,
            binding.finish().max(1),
            |request, window, cx| {
                LogView::read_on_pod(core, request, target, opened_on, window, cx)
            },
            true,
            window,
            cx,
        );
    }

    /// What a shell of `request` opened now is on: its cluster's connection, and the uid of its
    /// pod as its dialog or the detail pane it was asked for in has it. `None` when either is not
    /// known.
    fn shell_opens_on(
        &self,
        request: &ShellRequest,
        cx: &App,
    ) -> Option<(flint_core::handle::ReadOn, String)> {
        let read_on = self.cluster_summary(&request.cluster, cx)?.read_on()?;
        let shown = || {
            let detail = self.detail.as_ref()?.read(cx);
            let object = detail.object();
            if object.cluster != request.cluster
                || object.namespace.as_deref() != Some(request.namespace.as_str())
            {
                return None;
            }
            detail
                .shell_pods()
                .into_iter()
                .chain(detail.shell_pod())
                .find(|pod| pod.pod == request.pod)?
                .uid
        };
        let uid = request.uid.clone().or_else(shown)?;
        (!uid.is_empty()).then_some((read_on, uid))
    }

    /// Opens (or shows) the log tab for `request`, its session bound to `member` (a set row's
    /// admitted definition) if any and pinned to `server`.
    pub(in crate::ui) fn open_logs_bound(
        &mut self,
        request: LogRequest,
        member: Option<flint_core::handle::AdmittedMember>,
        server: Option<String>,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let core = self.session_core(member.as_ref(), cx);
        self.open_log_tab(
            request,
            member,
            0,
            |request, window, cx| LogView::at(core, request, server, window, cx),
            focus,
            window,
            cx,
        );
    }

    /// As [`Self::open_logs_bound`], the session bound to what its object was read on too
    /// ([`flint_core::handle::ReadOn`]).
    pub(in crate::ui) fn open_logs_read(
        &mut self,
        request: LogRequest,
        member: Option<flint_core::handle::AdmittedMember>,
        read_on: flint_core::handle::ReadOn,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let core = self.session_core(member.as_ref(), cx);
        let binding = read_binding(&read_on);
        self.open_log_tab(
            request,
            member,
            binding,
            |request, window, cx| LogView::read_on(core, request, read_on, window, cx),
            true,
            window,
            cx,
        );
    }

    /// Opens a log tab, or shows the one reading the same on the same cluster with the same
    /// `binding` ([`TabCluster::bound_to`], `0` for none).
    #[allow(clippy::too_many_arguments)]
    fn open_log_tab(
        &mut self,
        request: LogRequest,
        member: Option<flint_core::handle::AdmittedMember>,
        binding: u64,
        view: impl FnOnce(LogRequest, &mut Window, &mut Context<LogView>) -> LogView,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = TabKey::Logs(request.clone());
        let cluster = self.tab_cluster(&key, cx).bound_to(binding);
        let id = self.open_tab(
            key,
            cluster,
            |window, cx| DockTab::Logs(cx.new(|cx| view(request, window, cx))),
            focus,
            window,
            cx,
        );
        self.sets.keep_tab_pin(id, member);
    }

    /// Opens (or shows) a dock tab. With `focus` it takes focus. Without, focus stays where it
    /// is; and if that is in the dock, the tab the user is in stays shown and the new one opens
    /// behind it, so focus is never left in a tab that is not drawn.
    fn open_tab(
        &mut self,
        key: TabKey,
        cluster: TabCluster,
        build: impl FnOnce(&mut Window, &mut Context<Dock>) -> DockTab,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> u64 {
        self.clear_action_error(cx);
        let kept = (!focus).then(|| window.focused(cx)).flatten();
        let in_dock = kept.is_some() && self.dock.read(cx).has_focus(window, cx);
        let id = self.dock.update(cx, |dock, cx| {
            if in_dock {
                dock.add(key, cluster, build, window, cx)
            } else {
                dock.open(key, cluster, build, window, cx)
            }
        });
        if let Some(kept) = kept.filter(|_| !in_dock) {
            window.focus(&kept, cx);
        }
        cx.notify();
        id
    }

    /// Starts tab `id`'s ended session again (Reconnect Logs, Restart Shell) in a new tab beside
    /// it, keeping the ended one's output. A tab opened from a cluster set's row goes back only
    /// to the server it was admitted on, once the core confirms the context never left it.
    fn restart_tab(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(member) = self.sets.tab_pin(id).cloned() else {
            self.restart_tab_on(id, None, window, cx);
            return;
        };
        let Some(key) = self.dock.read(cx).tab(id).map(|t| t.item(cx).tab_key()) else {
            return;
        };
        let opening = match &key {
            TabKey::Logs(_) => Opening::ReconnectLogs,
            TabKey::Shell(_) => Opening::RestartShell,
            TabKey::Compare(..) | TabKey::Forwards | TabKey::Helm(_) | TabKey::SetLogs(_) => {
                return;
            }
        };
        let check = self.model.read(cx).core().check_member(&member);
        self.sets.restart = cx.spawn_in(window, async move |this, cx| {
            let changed = check.await;
            let _ = this.update_in(cx, |ws, window, cx| match changed {
                Some(why) => ws.refuse(refused(opening, &why), cx),
                None => ws.restart_tab_on(id, Some(member), window, cx),
            });
        });
    }

    /// [`Self::restart_tab`] once checked: on `member`'s server if it has one, else on the server
    /// its context points at now. Refused, saying why, while the cluster is not connected, and
    /// for a shell whose context points at another server than the tab was opened on, or, with a
    /// chosen command, is on another connection.
    fn restart_tab_on(
        &mut self,
        id: u64,
        member: Option<flint_core::handle::AdmittedMember>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(key) = self.dock.read(cx).tab(id).map(|t| t.item(cx).tab_key()) else {
            return;
        };
        let opening = match &key {
            TabKey::Logs(_) => Opening::ReconnectLogs,
            TabKey::Shell(_) => Opening::RestartShell,
            // Runs no session to start again, or (merged logs) one per cluster, each retrying.
            TabKey::Compare(..) | TabKey::Forwards | TabKey::Helm(_) | TabKey::SetLogs(_) => {
                return;
            }
        };
        if let Some(reason) = self.sessions_blocked(key.context(), cx) {
            self.refuse(refused(opening, &reason), cx);
            return;
        }
        if matches!(key, TabKey::Shell(_))
            && let Some(why) = self.writes_paused_why(key.context(), cx)
        {
            self.refuse(refused(opening, &why), cx);
            return;
        }
        if matches!(key, TabKey::Shell(_)) && self.is_protected(key.context(), cx) {
            let shown = self.cluster_names(cx).exact(key.context());
            self.refuse(refused(opening, &protected_reason(&shown)), cx);
            return;
        }
        // A shell starts again only on the server its tab was opened on: a context re-pointed
        // since would put the new shell, under the same tab and title, on another cluster.
        if matches!(key, TabKey::Shell(_))
            && let Some(why) = self.restart_server_changed(id, key.context(), cx)
        {
            self.refuse(refused(opening, &why), cx);
            return;
        }
        if let TabKey::Shell(request) = &key
            && let Some(why) = self.command_context_changed(request, cx)
        {
            self.refuse(refused(opening, &why), cx);
            return;
        }
        self.clear_action_error(cx);
        let cluster = self.tab_cluster(&key, cx);
        let server = match &member {
            Some(member) => Some(member.server().to_owned()),
            None => self.shown_server(key.context(), cx),
        };
        let core = self.session_core(member.as_ref(), cx);
        let opened = self.dock.update(cx, |dock, cx| {
            dock.open_beside(
                id,
                cluster,
                move |window, cx| match key {
                    TabKey::Logs(request) => {
                        DockTab::Logs(cx.new(|cx| LogView::at(core, request, server, window, cx)))
                    }
                    TabKey::Shell(request) => {
                        let session =
                            core.exec(request.exec_request(Default::default()).at(server));
                        DockTab::Shell(cx.new(|cx| TerminalView::new(session, request, window, cx)))
                    }
                    // It returned above: these tabs have no session to start again.
                    TabKey::Compare(..)
                    | TabKey::Forwards
                    | TabKey::Helm(_)
                    | TabKey::SetLogs(_) => {
                        unreachable!("these tabs do not restart")
                    }
                },
                window,
                cx,
            )
        });
        if let Some(opened) = opened {
            self.sets.keep_tab_pin(opened, member);
        }
    }

    /// Says why Logs or Shell did not open, over the dock, for [`ACTION_ERROR_SHOWN`].
    pub(in crate::ui) fn refuse(&mut self, why: String, cx: &mut Context<Self>) {
        self.show_action_error(why, false, cx);
    }

    /// [`Self::refuse`] for a reason that is about the cluster changing: it outlasts that change.
    pub(in crate::ui) fn refuse_held(&mut self, why: String, cx: &mut Context<Self>) {
        self.show_action_error(why, true, cx);
    }

    fn show_action_error(&mut self, why: String, held: bool, cx: &mut Context<Self>) {
        tracing::warn!("{why}");
        self.action_error = Some(why);
        self.action_error_held = held;
        let timer = cx.background_executor().timer(ACTION_ERROR_SHOWN);
        self._action_error = cx.spawn(async move |this, cx| {
            timer.await;
            let _ = this.update(cx, |ws, cx| {
                ws.action_error_held = false;
                ws.clear_action_error(cx);
            });
        });
        cx.notify();
    }

    /// Takes the reason a Logs or Shell did not open away: it no longer applies.
    fn clear_action_error(&mut self, cx: &mut Context<Self>) {
        if self.action_error_held {
            return;
        }
        if self.action_error.take().is_some() {
            self._action_error = Task::ready(());
            cx.notify();
        }
    }

    /// Why the last Logs or Shell did not open, while it is shown.
    #[cfg(any(test, feature = "automation"))]
    pub(in crate::ui) fn action_error(&self) -> Option<&str> {
        self.action_error.as_deref()
    }

    /// Opens (or shows) the shell tab for `request` in the dock, focusing it if `focus`. The
    /// session starts at the classic 80 by 24; the tab sends its real size once laid out.
    /// Refused, saying why, while its cluster is not connected.
    pub(in crate::ui) fn open_shell(
        &mut self,
        request: ShellRequest,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(reason) = self.sessions_blocked(&request.cluster, cx) {
            self.refuse(refused(Opening::Shell, &reason), cx);
            return;
        }
        // The core refuses too; this says so without opening a tab that fails at once.
        if self.is_protected(&request.cluster, cx) {
            let shown = self.cluster_names(cx).exact(&request.cluster);
            self.refuse(refused(Opening::Shell, &protected_reason(&shown)), cx);
            return;
        }
        let member = match self.session_member(&request.cluster, cx) {
            Ok(member) => member,
            Err(why) => {
                self.refuse(refused(Opening::Shell, &why), cx);
                return;
            }
        };
        if let Some(why) = self.writes_paused_why(&request.cluster, cx) {
            self.refuse(refused(Opening::Shell, &why), cx);
            return;
        }
        if let Some(why) = self.command_context_changed(&request, cx) {
            self.refuse(refused(Opening::Shell, &why), cx);
            return;
        }
        let core = self.session_core(member.as_ref(), cx);
        let key = TabKey::Shell(request.clone());
        let cluster = self.tab_cluster(&key, cx);
        let server = match &member {
            Some(member) => Some(member.server().to_owned()),
            None => self.shown_server(&request.cluster, cx),
        };
        let opened_on = self.shell_opens_on(&request, cx);
        let id = self.open_tab(
            key,
            cluster,
            |window, cx| {
                let session = core.exec(request.exec_request(Default::default()).at(server));
                DockTab::Shell(cx.new(|cx| {
                    let mut view = TerminalView::new(session, request, window, cx);
                    view.set_opened_on(opened_on);
                    view
                }))
            },
            focus,
            window,
            cx,
        );
        self.sets.keep_tab_pin(id, member);
    }

    /// The cluster a session opened on `context` now runs on: the context and its server.
    fn tab_cluster(&self, key: &TabKey, cx: &App) -> TabCluster {
        let context = key.context();
        let summary = self.cluster_summary(context, cx);
        let definition = match key {
            // The core ends a shell on any change of the exact URL, and a log session only when
            // the endpoint changes. A comparison depends on neither.
            TabKey::Shell(_) | TabKey::Helm(_) => summary.map_or(0, |c| c.definition),
            TabKey::Logs(_) => summary.map_or(0, |c| c.endpoint),
            // Each member's session, and each forward, is bound on its own.
            TabKey::Compare(..) | TabKey::SetLogs(_) | TabKey::Forwards => 0,
        };
        TabCluster::new(context, self.shown_server(context, cx).as_deref()).defined_by(definition)
    }

    /// Why tab `id`'s session cannot start again on `context`: the context points at another
    /// API server now than the one the tab was opened on. `None` while it points there.
    fn restart_server_changed(&self, id: u64, context: &str, cx: &App) -> Option<String> {
        let (cluster, _) = self.dock.read(cx).tab_cluster(id)?;
        let now = self.shown_server(context, cx);
        if cluster.is_at(now.as_deref()) {
            return None;
        }
        Some(dock_model::restart_server_changed(
            context,
            cluster.server.as_deref(),
            now.as_deref(),
        ))
    }

    /// Why `request`'s chosen command does not run now: its cluster is on another slot or
    /// definition than the dialog was confirmed on, such as another user at the same server. A
    /// plain Shell is bound to none. The core checks it again when it admits the exec.
    fn command_context_changed(&self, request: &ShellRequest, cx: &App) -> Option<String> {
        let on = request.on?;
        (self.slot_on(&request.cluster, cx) != Some(on)).then(|| {
            let now = self.shown_server(&request.cluster, cx);
            dock_model::command_context_changed(&request.cluster, now.as_deref())
        })
    }

    /// The server `context` shows now, as the cluster list has it: what a tab opened on it is
    /// labelled with, and what its log session is pinned to.
    fn shown_server(&self, context: &str, cx: &App) -> Option<String> {
        self.cluster_summary(context, cx)
            .and_then(|c| c.info.server.clone())
    }

    /// Tells the dock kubeconfig's contexts (its chips tell alike names apart), and ends the
    /// shells whose context was re-pointed at another server (see [`Dock::check_servers`]).
    fn check_dock_servers(&mut self, cx: &mut Context<Self>) {
        let contexts: Vec<String> = self
            .model
            .read(cx)
            .clusters
            .iter()
            .map(|c| c.info.name.clone())
            .collect();
        self.dock
            .update(cx, |dock, cx| dock.set_contexts(contexts, cx));
        if self.dock.read(cx).tab_count() == 0 {
            return;
        }
        // By server only: a context that started over at the same server (a namespace edit, a
        // rotated token) is the same cluster to a shell. One re-pointed and put back between
        // reads is not reused (`TabCluster`), and is ended by the core, which checks each shell's
        // pin against the context's history. A server the core has not confirmed may be a
        // fallback while a kubeconfig file can't be read: its shells are left running.
        let servers = confirmed_servers(&self.model.read(cx).clusters);
        self.dock.update(cx, |dock, cx| {
            dock.check_servers(|context| servers.get(context).cloned(), cx)
        });
    }

    /// Tells the detail pane whether sessions can open on its object's cluster, so its Logs and
    /// Shell are disabled, saying why, while the cluster is not connected.
    pub(super) fn tell_detail_sessions_blocked(&mut self, cx: &mut Context<Self>) {
        self.tell_detail_recording(cx);
        let Some(detail) = self.detail.clone() else {
            return;
        };
        let cluster = detail.read(cx).object().cluster.clone();
        let why = self.sessions_blocked(&cluster, cx);
        let protected = self.is_protected(&cluster, cx);
        let writes_paused = self.writes_paused_why(&cluster, cx);
        let label = self.cluster_names(cx).exact(&cluster);
        // A set's row stays on its admitted server, which the write gate then holds it to.
        let server = match self.sets.member(&cluster) {
            Some(member) => Some(member.server().to_owned()),
            None => self
                .cluster_summary(&cluster, cx)
                .and_then(|c| c.info.server.clone()),
        };
        // `None` for a context that is gone; an unconfirmed one says nothing yet.
        let endpoint = self
            .cluster_summary(&cluster, cx)
            .map(|c| c.confirmed.then_some(c.endpoint));
        let (connection, unsettled) =
            self.cluster_summary(&cluster, cx)
                .map_or((None, false), |c| {
                    (
                        Some((c.generation, c.definition)),
                        c.provisional || c.paused,
                    )
                });
        let connections = self.model.read(cx).connections(&cluster);
        let kind = detail.read(cx).object().kind.clone();
        let scalable = self.kind_scale_paths(&cluster, &kind, cx).is_some();
        let thresholds = self
            .model
            .read(cx)
            .settings
            .thresholds_for(&cluster, server.as_deref());
        detail.update(cx, |d, cx| {
            d.set_sessions_blocked(why, cx);
            d.set_protected(protected, label, cx);
            d.set_row_writes_paused(writes_paused, cx);
            d.set_server(server);
            d.set_thresholds(thresholds, cx);
            match endpoint {
                Some(Some(endpoint)) => d.note_endpoint(endpoint, cx),
                Some(None) => {}
                None => d.note_context_gone(cx),
            }
            d.set_access_scalable(scalable, cx);
            d.set_access_connection(connection, unsettled, cx);
            d.note_connections(connections, cx);
        });
    }

    /// Confirms a reviewed edit from the detail pane, naming its cluster, and runs it. `reviewed_on`
    /// guards the connection the review started on: the confirmation is bound to that, not to the
    /// one it opens on.
    fn confirm_detail_write(
        &mut self,
        review: &flint_core::write::WriteReview,
        reviewed_on: Option<super::write_binding::ConnectionGuard>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(detail) = self.detail.as_ref() else {
            return;
        };
        // The handle it was reviewed through: a set's row runs bound to its member too.
        let core = detail.read(cx).write_core().clone();
        let detail = detail.downgrade();
        let names = self.cluster_names(cx);
        let handle = window.window_handle();
        // The same claim as the row actions: one write at a time per object.
        let key = resource_actions::WriteKey::of(review.target());
        // Only for the server the review named, on the connection the review started on:
        // otherwise it is already about another connection.
        let guard = self
            .cluster_summary(&review.target().cluster, cx)
            .filter(|c| c.info.server == review.target().server)
            .and(reviewed_on)
            .filter(|guard| guard.holds(cx));
        let Some(guard) = guard else {
            self.refuse(super::write_binding::connection_changed_text(), cx);
            return;
        };
        let begin = {
            let (key, detail) = (key.clone(), detail.clone());
            // A context moved under the open confirmation stays refused even if it came back.
            move |cx: &mut App| match match detail
                .read_with(cx, |d, _| d.edit_moved_refusal())
                .ok()
                .flatten()
            {
                Some(why) => Err(why),
                None => resource_actions::claim(&key, resource_actions::RunningWrite::YamlEdit, cx),
            } {
                Ok(()) => {
                    let _ = detail.update(cx, |d, cx| d.edit_applying(cx));
                    true
                }
                Err(why) => {
                    let detail = detail.clone();
                    // This runs inside the dialog's update of this window, which cannot be
                    // updated again until that ends.
                    cx.defer(move |cx| {
                        let _ = handle.update(cx, |_, window, cx| {
                            let _ = detail.update(cx, |d, cx| {
                                d.edit_applied(
                                    Err(flint_core::write::WriteError::Failed(why)),
                                    window,
                                    cx,
                                )
                            });
                        });
                    });
                    false
                }
            }
        };
        write_confirm::open_noted(
            window,
            cx,
            core,
            review.clone(),
            &names,
            None,
            guard,
            None,
            begin,
            |_, _| {},
            move |result, cx| {
                // First, and outside the window: a closed one must not keep the object claimed.
                resource_actions::release(&key, cx);
                let detail = detail.clone();
                let _ = handle.update(cx, |_, window, cx| {
                    let _ = detail.update(cx, |d, cx| d.edit_applied(result, window, cx));
                });
            },
        );
    }

    /// Tells each shell tab why its Restart shell cannot run, if it cannot: its context is
    /// gone or has no server, or its cluster is protected, when Unlock… is offered beside it
    /// (UP-54).
    fn tell_shells_protected(&mut self, cx: &mut Context<Self>) {
        let shells: Vec<_> = self.dock.read(cx).terminals().cloned().collect();
        for shell in shells {
            let cluster = shell.read(cx).tab_key().context().to_owned();
            let blocked = self.restart_blocked(&cluster, cx);
            shell.update(cx, |s, cx| s.set_restart_blocked(blocked, cx));
        }
        let logs: Vec<_> = self.dock.read(cx).log_views().cloned().collect();
        for log in logs {
            let cluster = log.read(cx).tab_key().context().to_owned();
            let blocked = self.sessions_blocked(&cluster, cx);
            log.update(cx, |l, cx| l.set_reconnect_blocked(blocked, cx));
        }
    }

    /// Why a shell on `cluster` cannot start again, as far as the context and its protection
    /// say.
    fn restart_blocked(&self, cluster: &str, cx: &App) -> Option<RestartBlocked> {
        let blocked = |why: String, unlock| Some(RestartBlocked { why, unlock });
        match self.cluster_summary(cluster, cx) {
            None => blocked(format!("no kubeconfig context named {cluster}"), false),
            Some(c) if c.info.server.is_none() => {
                blocked(format!("{cluster} has no API server in kubeconfig"), false)
            }
            Some(c) if self.model.read(cx).writes_paused(c) => blocked(
                writes_paused_reason(&self.cluster_names(cx).exact(cluster)),
                false,
            ),
            Some(_) if self.is_protected(cluster, cx) => blocked(
                protected_reason(&self.cluster_names(cx).exact(cluster)),
                true,
            ),
            Some(_) => None,
        }
    }

    /// Closes a confirmation whose object a copy fetched by `detail` shows changed. Every detail
    /// pane of the window has it, a cluster set's included.
    pub(in crate::ui) fn close_confirmations_on_change(
        detail: &Entity<DetailView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Subscription {
        cx.observe_in(detail, window, |ws, _, window, cx| {
            ws.close_changed_confirmations(window, cx);
        })
    }

    /// Closes, once this update is done, each confirmation whose object the detail pane shows
    /// changed, or no longer shows.
    pub(in crate::ui) fn close_changed_confirmations(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !gpui_kit::component::WindowExt::has_active_dialog(window, cx) {
            return;
        }
        let this = cx.weak_entity();
        window.defer(cx, move |window, cx| {
            if let Some(why) = confirm::close_changed(window, cx) {
                let _ = this.update(cx, |ws, cx| ws.confirmation_closed(why, window, cx));
            }
        });
    }

    /// Brings the navigation and main area in line with the model: the active cluster and its
    /// discovery.
    /// Gives the open list the thresholds in force for its cluster, which Settings may have changed.
    fn push_list_thresholds(&self, cx: &mut Context<Self>) {
        let Some(list) = &self.list else {
            return;
        };
        let model = self.model.read(cx);
        let cluster = list.read(cx).cluster().to_owned();
        let server = model
            .clusters
            .iter()
            .find(|c| c.info.name == cluster)
            .and_then(|c| c.info.server.as_deref());
        let thresholds = model.settings.thresholds_for(&cluster, server);
        list.update(cx, |list, cx| list.set_thresholds(thresholds, cx));
    }

    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if confirm::newest_is_stale(window, cx) {
            let this = cx.weak_entity();
            window.defer(cx, move |window, cx| {
                if confirm::close_stale(window, cx) {
                    let why = super::write_binding::connection_changed_text();
                    let _ = this.update(cx, |ws, cx| ws.confirmation_closed(why, window, cx));
                }
            });
        }
        self.push_list_thresholds(cx);
        self.check_dock_servers(cx);
        self.tell_detail_sessions_blocked(cx);
        self.tell_shells_protected(cx);
        self.check_set_row(cx);
        self.check_set_watch_note(cx);
        let model = self.model.read(cx);
        let active = model.active.clone();
        let core = model.core().clone();
        let failed = model
            .active_cluster()
            .is_some_and(|c| matches!(c.state, ConnectionState::Failed(_)));
        let waiting = model
            .active_cluster()
            .is_some_and(|c| c.state == ConnectionState::AwaitingConfirmation);
        let discovered = active
            .as_ref()
            .and_then(|c| model.discovered(c))
            .cloned()
            .unwrap_or_default();
        match model.active_cluster() {
            Some(c) => self.server_moves.observe(
                &c.info.name,
                c.endpoint,
                c.confirmed,
                c.info.server.as_deref(),
            ),
            None => self.server_moves.clear(),
        }
        let generation = model.active_cluster().map(|c| c.generation);
        let moved = active != self.cluster;
        let cluster_changed = moved || generation != self.generation;
        if cluster_changed {
            self.generation = generation;
            // Switching clusters closes the old cluster's views; dropping the list drops its
            // subscription (UP-24).
            let previous_cluster = std::mem::replace(&mut self.cluster, active.clone());
            self.forget_places();
            // Selecting a member (to sign in to it, say) keeps the set's list open.
            // So does disconnecting the member that was selected.
            let member_left = active.is_none()
                && previous_cluster
                    .as_deref()
                    .is_some_and(|c| self.sets.member_disconnected(c));
            // A cluster an alert click moved to after the person navigated is no one's choice:
            // the open set stays until the selection is restored.
            let stale_alert =
                self.sets.is_open() && self.alert_click_cancelled(active.as_deref(), cx);
            if !self.sets.has_member(active.as_deref()) && !member_left && !stale_alert {
                self.close_list(cx);
            }
            // Its filter or YAML, if one had focus that has moved on (to a dock tab, say): focus
            // may never come back through `reclaim_focus`, nor a list open here. One that still
            // has focus goes when the workspace takes focus back.
            release_unfocused_input(window, cx);
            self.namespaces.clear();
            self.namespaces_state = SyncState::Idle;
            self._namespaces = match &active {
                Some(cluster) => {
                    // For kinds the user may not list in all namespaces (namespace-limited
                    // lists), the core needs the filter too.
                    let filter = self.ui_state.namespace_filter(cluster).to_vec();
                    let id = cluster.clone();
                    self.model
                        .update(cx, |m, _| m.set_namespace_filter(id, filter));
                    self.watch_namespaces(&core, cluster, cx)
                }
                None => Task::ready(()),
            };
        }
        let listed: HashSet<ClusterId> = self
            .model
            .read(cx)
            .clusters
            .iter()
            .map(|c| c.info.name.clone())
            .collect();
        let model = self.model.clone();
        self.nav.update(cx, |nav, cx| {
            nav.retain_clusters(|cluster| listed.contains(cluster));
            let model = model.read(cx);
            nav.retain_sections(|cluster| model.discovered(cluster));
            nav.set_connection_failed(failed, cx);
            nav.set_awaiting_confirmation(waiting, cx);
            nav.set_cluster(
                active.clone(),
                discovered.discovery.clone(),
                discovered.error.clone(),
                cx,
            );
            if cluster_changed {
                nav.set_states(Vec::new(), Vec::new(), cx);
            }
        });
        self.load_nav_more(cx);
        // The overview first: opening it closes a set, whose held members then need no feed.
        self.show_alert_overview(cluster_changed, window, cx);
        self.refresh_set_kinds(cx);
        // An open switcher follows the active cluster and its discovery.
        self.refresh_switcher(cx);
        // Nothing opens for a cluster a cancelled alert click moved to, over an open set.
        if self.sets.is_open() && self.alert_click_cancelled(self.cluster.as_deref(), cx) {
            return;
        }
        // A click that only selected its cluster leaves what to show in it to the rest of this.
        let only_selects = self.home.only_selects();
        if self.finish_cross_cluster_problem(moved, window, cx) && !only_selects {
            return;
        }
        let connected = self
            .model
            .read(cx)
            .active_cluster()
            .is_some_and(|c| matches!(c.state, ConnectionState::Connected(_)));
        self.follow_external_secrets(discovered.discovery.as_deref(), connected, window, cx);
        let (Some(cluster), Some(discovery)) = (active, discovered.discovery) else {
            // A kept cluster whose feed was handed over reads it at once: its overview needs no
            // discovery of the slot, which connects for writes alone.
            let read = self
                .model
                .read(cx)
                .active_coverage()
                .is_some_and(|coverage| coverage.watching());
            if discovered.error.is_some() || read {
                self.open_overview_without_discovery(window, cx);
            }
            return;
        };
        // Nothing opens by itself behind the Recordings or Action Log screen: it would close it.
        if self.list.is_some()
            || self.dashboard.is_some()
            || self.external_secrets.is_some()
            || self.sets.is_open()
            || self.local_screen_open()
        {
            return;
        }
        let entries = || {
            discovery
                .navigation
                .sections
                .iter()
                .flat_map(|s| s.entries.iter())
        };
        if let Some(view) = self.startup_view.take() {
            // Names as kubectl takes them (`deploy`, `po`, `Deployment.apps`), resolved by the
            // core's resolver.
            let entry = match discovery.nav_entry(&view.kind) {
                Ok(entry) => Some(entry.clone()),
                Err(e @ flint_core::NavEntryError::Unresolved(_)) => {
                    tracing::warn!(kind = view.kind, "FLINT_VIEW names no kind: {e}");
                    None
                }
                Err(e @ flint_core::NavEntryError::NotInNavigation(_)) => {
                    tracing::warn!(kind = view.kind, "FLINT_VIEW cannot be opened: {e}");
                    None
                }
            };
            if let Some(entry) = entry {
                self.restore_kind(&entry, window, cx);
                if let (Some(list), Some(name)) = (&self.list, view.name) {
                    list.update(cx, |list, cx| {
                        list.select_when_listed(view.namespace, name, cx)
                    });
                }
            }
        } else if let Some(entry) = self
            .ui_state
            .last_view(&cluster)
            .and_then(|kind| entries().find(|e| e.id.as_str() == kind))
            .cloned()
        {
            // The kind last open on this cluster, also after a restart.
            self.restore_kind(&entry, window, cx);
        }
        // A saved kind in a group discovery could not vouch for may come with its next retry.
        let saved_may_come = self
            .ui_state
            .last_view(&cluster)
            .is_some_and(|kind| may_still_be_discovered(&discovery, kind));
        if self.list.is_none() && !saved_may_come {
            self.open_default_overview(window, cx);
        }
    }

    /// Discovery failed with nothing asked for, so there are no kinds to pick: the overview
    /// needs none. An explicit or saved kind waits for discovery to work instead.
    fn open_overview_without_discovery(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pending = self.startup_view.is_some()
            || self
                .cluster
                .as_deref()
                .is_some_and(|cluster| self.ui_state.last_view(cluster).is_some());
        if !pending
            && self.list.is_none()
            && self.dashboard.is_none()
            && self.external_secrets.is_none()
            && !self.sets.is_open()
        {
            self.open_default_overview(window, cx);
        }
    }

    /// Keeps `self.namespaces` in step with the cluster's namespaces, for the filter.
    fn watch_namespaces(
        &self,
        core: &flint_core::CoreHandle,
        cluster: &str,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        let mut subscription = core.subscribe(cluster, &KindId::namespaces());
        cx.spawn(async move |this, cx| {
            while subscription.changed().await {
                let snapshot = subscription.latest();
                let names: Vec<String> = snapshot.names().into_iter().map(str::to_owned).collect();
                let state = snapshot.state.clone();
                if this
                    .update(cx, |this, cx| {
                        if this.namespaces != names || this.namespaces_state != state {
                            this.namespaces = names;
                            this.namespaces_state = state;
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
    }

    fn close_list(&mut self, cx: &mut Context<Self>) {
        // Another kind, list or cluster: a reason given for the rows left no longer applies.
        self.clear_action_error(cx);
        self.leave_set(cx);
        self.list = None;
        self.drop_pane_unless_edited(cx);
        self._list_subscriptions.clear();
        if let Some((view, _)) = self.dashboard.take() {
            self.last_overview = view.read(cx).last_overview();
            self.nav.update(cx, |nav, cx| nav.set_overview(false, cx));
            self.show_problems(cx);
        }
        self.close_external_secrets(cx);
    }

    #[cfg(test)]
    pub(in crate::ui) fn dashboard_view(&self) -> Option<Entity<DashboardView>> {
        self.dashboard.as_ref().map(|(view, _)| view.clone())
    }

    #[cfg(test)]
    pub(in crate::ui) fn save_last_view_for_test(&mut self, cluster: &str, kind: &str) {
        let _ = self.ui_state.set_last_view(cluster, kind);
    }

    #[cfg(test)]
    pub(in crate::ui) fn cluster_filter_focus_for_test(&self, cx: &App) -> FocusHandle {
        self.cluster_filter.read(cx).focus_handle(cx)
    }

    #[cfg(test)]
    pub(in crate::ui) fn sidebar_focus_for_test(&self) -> FocusHandle {
        self.sidebar_focus.clone()
    }

    #[cfg(test)]
    pub(in crate::ui) fn saved_namespace_filter(&self, cluster: &str) -> Vec<String> {
        self.ui_state.namespace_filter(cluster).to_vec()
    }

    #[cfg(test)]
    pub(in crate::ui) fn show_alert_overview_for_test(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_alert_overview(false, window, cx);
    }

    /// Whether `cluster` is where an alert click moved the selection after the person had
    /// navigated: the click is cancelled, and its answer asks for the earlier selection again.
    fn alert_click_cancelled(&self, cluster: Option<&str>, cx: &App) -> bool {
        let (Some(cluster), Some(center)) = (
            cluster,
            cx.try_global::<super::alert_center::Alerts>()
                .map(|alerts| alerts.0.clone()),
        ) else {
            return false;
        };
        center
            .read(cx)
            .cancelled_activation_of(cluster, self.model.read(cx).navigation_epoch)
    }

    /// Shows the overview an opened alert asked for, once this is its cluster. A move to another
    /// cluster first drops the request.
    fn show_alert_overview(&mut self, moved: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(center) = cx
            .try_global::<super::alert_center::Alerts>()
            .map(|alerts| alerts.0.clone())
        else {
            return;
        };
        let Some(wanted) = center.read(cx).wanted_overview().cloned() else {
            return;
        };
        if wanted.goal == AlertGoal::Fleet {
            // Home selects no cluster, so nothing waits for one.
            center.update(cx, |center, _| center.clear_overview());
            self.open_home(window, cx);
            return;
        }
        let here = self.cluster.as_deref() == Some(wanted.context.as_str())
            && self.generation == Some(wanted.generation);
        if here || moved {
            center.update(cx, |center, _| center.clear_overview());
        }
        if !here {
            return;
        }
        match wanted.goal.clone() {
            AlertGoal::Object(object) => self.open_alert_object(&wanted, object, window, cx),
            AlertGoal::Overview | AlertGoal::Fleet => {
                // Asked for by opening the alert: in front of Home too, and a problem click
                // waiting on this cluster is over.
                self.navigated(cx);
                self.leave_home();
                self.open_dashboard(window, cx);
            }
        }
    }

    /// Opens a connected cluster on its overview when nothing else was asked for. A paused
    /// cluster stays as it is, so no feed starts, and a set being admitted is not cancelled.
    fn open_default_overview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Not behind the Recordings or Action Log screen, which it would close.
        if self.local_screen_open() {
            return;
        }
        let model = self.model.read(cx);
        // A feed reads it: its own slot's, or a kept one handed over while the slot connects.
        let ready = model.active_cluster().is_some_and(|cluster| {
            model.coverage(cluster).watching() && !model.sessions_paused(cluster)
        });
        if ready && !self.sets.is_opening() {
            // Connecting from the sidebar leaves focus there, so its arrows keep working.
            let take_focus =
                self.palette.is_none() && !self.sidebar_focus.contains_focused(window, cx);
            self.show_dashboard(take_focus, true, window, cx);
        }
    }

    /// Shows the active cluster's overview in place of its list. Go Back returns to the list.
    fn open_dashboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show_dashboard(true, true, window, cx);
    }

    /// Shows the overview for Go Back and Go Forward, which keep the history themselves.
    pub(super) fn show_overview(
        &mut self,
        remember: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_dashboard(true, remember, window, cx);
    }

    fn show_dashboard(
        &mut self,
        take_focus: bool,
        remember: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (Some(cluster), Some(generation)) = (self.cluster.clone(), self.generation) else {
            return;
        };
        if let Some((view, _)) = &self.dashboard {
            if take_focus {
                let focus = view.read(cx).focus_handle(cx);
                window.focus(&focus, cx);
            }
            return;
        }
        if self.asks_before_leaving(window, cx, move |ws, window, cx| {
            ws.show_dashboard(take_focus, remember, window, cx)
        }) {
            return;
        }
        if remember {
            self.remember_place(&keys::Place::overview(), cx);
        }
        self.close_list(cx);
        let model = self.model.clone();
        let range = self.dashboard_range;
        let last = self.last_overview.take();
        let view =
            cx.new(|cx| DashboardView::following(model, cluster, generation, range, last, cx));
        let events = cx.subscribe_in(&view, window, Self::on_dashboard_event);
        if take_focus {
            let focus = view.read(cx).focus_handle(cx);
            window.focus(&focus, cx);
        }
        release_unfocused_input(window, cx);
        self.dashboard = Some((view, events));
        self.nav.update(cx, |nav, cx| nav.set_overview(true, cx));
        self.show_problems(cx);
        cx.notify();
    }

    /// A problem tile opens its kind's list, narrowed to the objects it counted.
    fn on_dashboard_event(
        &mut self,
        view: &Entity<DashboardView>,
        event: &DashboardEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let problems = match event {
            DashboardEvent::OpenFilteredList(category) => {
                view.read(cx).problem_list(*category).cloned()
            }
            DashboardEvent::OpenShortWorkloads(kind) => {
                view.read(cx).short_workloads(kind).cloned()
            }
            DashboardEvent::OpenHeldObjects(kind) => view.read(cx).held_list(kind),
            DashboardEvent::CannotOpen(why) => {
                self.refuse(why.clone(), cx);
                return;
            }
            DashboardEvent::HistoryRangeChanged(range) => {
                self.dashboard_range = *range;
                return;
            }
            DashboardEvent::Copy(command) => {
                cx.write_to_clipboard(ClipboardItem::new_string(command.clone()));
                self.show_copied("the install command".to_owned(), cx);
                return;
            }
        };
        let Some(problems) = problems else {
            return;
        };
        self.open_problem_list(problems, window, cx);
    }

    fn open_problem_list(
        &mut self,
        problems: super::dashboard::ProblemList,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self.nav_entry(problems.kind, cx) else {
            // A kept feed may show its counts before the cluster's own connection has listed
            // its kinds: its lists open once that connection is made.
            let model = self.model.read(cx);
            let discovered = model
                .active
                .as_ref()
                .and_then(|active| model.discovered(active))
                .is_some_and(|found| found.discovery.is_some());
            let why = if discovered {
                format!("This cluster does not list {}.", problems.filter.label)
            } else {
                format!(
                    "Still connecting: {} open once the connection is made.",
                    problems.filter.label
                )
            };
            self.refuse(why, cx);
            return;
        };
        self.navigated(cx);
        self.open_kind(&entry, window, cx);
        if let Some(list) = &self.list {
            list.update(cx, |list, cx| {
                list.show_counted(problems.filter, window, cx);
            });
        }
    }

    /// Opens `entry`'s list at the user's asking, in front of any detail in a narrow window.
    fn open_kind(&mut self, entry: &NavEntry, window: &mut Window, cx: &mut Context<Self>) {
        // A list asked for must be seen: it gives the main area back from a maximized dock.
        self.dock_maximized = false;
        self.list_in_front = true;
        self.show_kind(entry, true, true, window, cx);
        cx.notify();
    }

    /// Opens `entry`'s list on its own (the view last open on the cluster, `FLINT_VIEW`), not
    /// at the user's asking: it takes focus only if the palette, the switcher or a dialog is not
    /// open, so they stay open with what was typed and keep their keys.
    fn restore_kind(&mut self, entry: &NavEntry, window: &mut Window, cx: &mut Context<Self>) {
        let dialog = gpui_kit::component::WindowExt::has_active_dialog(window, cx);
        let take_focus = self.palette.is_none() && !dialog;
        self.show_kind(entry, true, take_focus, window, cx);
    }

    /// Opens `entry`'s list (unless it is open), with focus when `take_focus`. With `remember`, Go Back can
    /// return to the list and object shown before.
    fn show_kind(
        &mut self,
        entry: &NavEntry,
        remember: bool,
        take_focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.show_kind_in_set(entry, window, cx) {
            return;
        }
        let Some(cluster) = self.cluster.clone() else {
            return;
        };
        if let Some(list) = self
            .list
            .as_ref()
            .filter(|l| *l.read(cx).kind() == entry.id)
        {
            // Open already: it takes focus, as a new one would (Enter on it in the
            // navigation).
            if take_focus {
                let focus = list.read(cx).focus_handle().clone();
                window.focus(&focus, cx);
                release_unfocused_input(window, cx);
                // Asking for the kind again shows all of it.
                list.update(cx, |list, cx| list.show_only(None, cx));
            }
            return;
        }
        if remember {
            let next = keys::Place {
                kind: entry.id.clone(),
                object: None,
                seen: None,
            };
            self.remember_place(&next, cx);
        }
        self.close_list(cx);
        let core = self.model.read(cx).core().clone();
        let namespaces = self.ui_state.namespace_filter(&cluster).to_vec();
        let remembered = Remembered {
            sort: self
                .ui_state
                .list_sort(&cluster, entry.id.as_str())
                .cloned(),
            widths: self.ui_state.list_widths(&cluster, entry.id.as_str()),
            show_old_revisions: self.ui_state.show_old_revisions(&cluster),
        };
        let list = cx.new(|cx| {
            ResourceList::new(
                core,
                cluster.clone(),
                entry,
                namespaces,
                remembered,
                window,
                cx,
            )
        });
        // Every kind: any object can be compared, and a menu with no entries never shows.
        let menu = row_menu::row_menu(cx.weak_entity());
        list.update(cx, |list, _| list.set_row_menu(menu));
        self._list_subscriptions = vec![cx.subscribe_in(&list, window, Self::on_list_event)];
        if take_focus {
            let focus = list.read(cx).focus_handle().clone();
            window.focus(&focus, cx);
        }
        // The closed list's filter, if it had focus.
        release_unfocused_input(window, cx);
        self.list = Some(list);
        self.push_list_thresholds(cx);
        let save = self.ui_state.set_last_view(&cluster, entry.id.as_str());
        self.persist(save, cx);
        let selected = Some(entry.id.clone());
        self.nav
            .update(cx, |nav, cx| nav.set_selected(selected, cx));
        cx.notify();
    }

    fn on_list_event(
        &mut self,
        list: &Entity<ResourceList>,
        event: &ListEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            ListEvent::Selected(None) | ListEvent::OldRevisionHidden => {
                let revision_hidden = matches!(event, ListEvent::OldRevisionHidden);
                if self.unapplied_edit(cx).is_some() {
                    if list.update(cx, |list, cx| list.undo_selection(cx)) {
                        if !revision_hidden {
                            let list = list.clone();
                            self.asks_before_leaving(window, cx, move |_, _, cx| {
                                list.update(cx, |list, cx| list.clear_selection(cx));
                            });
                        }
                    } else {
                        self.drop_pane_unless_edited(cx);
                    }
                    return;
                }
                self.menu_row_pending = false;
                self.clear_action_error(cx);
                let detail_focused = self.detail.as_ref().is_some_and(|detail| {
                    detail.read(cx).focus_handle().contains_focused(window, cx)
                });
                self.detail = None;
                self._detail_subscriptions.clear();
                self.close_changed_confirmations(window, cx);
                let focus = list.read(cx).focus_handle().clone();
                if !revision_hidden || detail_focused || focus.is_focused(window) {
                    window.focus(&focus, cx);
                }
                // The closed pane's YAML, if it had focus.
                release_unfocused_input(window, cx);
            }
            ListEvent::Selected(Some(selected)) => {
                let rows = list.read(cx);
                let object = ObjectRef {
                    cluster: rows.cluster().to_owned(),
                    kind: rows.kind().clone(),
                    kind_label: rows.label().to_owned(),
                    namespace: selected.namespace.clone(),
                    name: selected.name.clone(),
                    uid: selected.uid.clone(),
                };
                if self
                    .detail
                    .as_ref()
                    .is_some_and(|d| *d.read(cx).object() == object)
                {
                    self.held_edit = None;
                    return;
                }
                if self.unapplied_edit(cx).is_some() {
                    if list.update(cx, |list, cx| list.undo_selection(cx)) {
                        let (list, wanted) = (list.clone(), selected.clone());
                        self.asks_before_leaving(window, cx, move |_, window, cx| {
                            list.update(cx, |list, cx| list.reselect(&wanted, window, cx));
                        });
                    }
                    return;
                }
                // Opened from a row: the switcher lists it among the recent objects.
                self.history.opened(
                    object.kind.clone(),
                    object.namespace.clone(),
                    object.name.clone(),
                );
                // Moving between rows keeps the tab the user was on.
                let tab = if std::mem::take(&mut self.startup_yaml) {
                    DetailTab::Yaml
                } else {
                    self.detail
                        .as_ref()
                        .map_or(DetailTab::Overview, |d| d.read(cx).tab())
                };
                // A reason given for the row left no longer applies.
                self.clear_action_error(cx);
                let core = self.model.read(cx).core().clone();
                let startup_logs = std::mem::take(&mut self.startup_logs);
                let guards = super::write_binding::ConnectionGuards::new(&self.model);
                let fingerprint = self.read_fingerprint(&object.cluster, cx);
                let detail = cx.new(|cx| {
                    let mut detail = DetailView::new(core, object, tab, window, cx);
                    detail.set_connection_guards(guards);
                    detail.set_read_fingerprint(fingerprint);
                    if startup_logs {
                        detail.open_logs_when_loaded(cx);
                    }
                    detail
                });
                list.update(cx, |list, _| list.track_revision_detail(&detail));
                self._detail_subscriptions =
                    vec![
                        Self::close_confirmations_on_change(&detail, window, cx),
                        cx.subscribe_in(&detail, window, move |this, _, event, window, cx| {
                            match event {
                                DetailEvent::Close => this.close_detail(window, cx),
                                DetailEvent::OpenLogs(request, focus) => {
                                    let focus = takes_focus(focus, window, cx);
                                    this.open_logs(request.clone(), focus, window, cx)
                                }
                                DetailEvent::OpenShell(request, focus) => {
                                    let focus = takes_focus(focus, window, cx);
                                    this.open_shell(request.clone(), focus, window, cx)
                                }
                                DetailEvent::WaitEnded(opened, focus) => {
                                    this.open_after_wait(opened, focus, window, cx)
                                }
                                DetailEvent::Refused(why) => this.refuse(why.clone(), cx),
                                DetailEvent::ConfirmWrite(review, reviewed_on) => this
                                    .confirm_detail_write(review, reviewed_on.clone(), window, cx),
                            }
                        }),
                    ];
                self.detail = Some(detail);
                // The replaced pane's YAML, if it had focus and focus has moved on.
                release_unfocused_input(window, cx);
                self.tell_detail_sessions_blocked(cx);
            }
            ListEvent::SortChanged(sort) => {
                let list = list.read(cx);
                let save =
                    self.ui_state
                        .set_list_sort(list.cluster(), list.kind().as_str(), sort.clone());
                self.persist(save, cx);
            }
            ListEvent::ShowOldRevisionsChanged(show) => {
                let save = self
                    .ui_state
                    .set_show_old_revisions(list.read(cx).cluster(), *show);
                self.persist(save, cx);
            }
            ListEvent::WidthsChanged(widths) => {
                let list = list.read(cx);
                let save = self.ui_state.set_list_widths(
                    list.cluster(),
                    list.kind().as_str(),
                    widths.clone(),
                );
                self.persist(save, cx);
            }
            ListEvent::SelectedChanged => {
                if let Some(detail) = &self.detail {
                    detail.update(cx, |detail, cx| detail.refresh(window, cx));
                }
            }
            ListEvent::SelectedGone => {
                if let Some(detail) = &self.detail {
                    detail.update(cx, |detail, cx| detail.mark_gone(cx));
                }
            }
        }
        cx.notify();
    }

    /// Whether a namespace filter applies to what is shown: an open set's combined list, or a
    /// cluster. A set never touches a cluster's saved filter.
    pub(super) fn namespace_filter_applies(&self, cx: &App) -> bool {
        if self.sets.is_open() {
            self.set_list_shown(cx).is_some()
        } else {
            self.cluster.is_some()
        }
    }

    /// The namespace filter of what is shown: the open set's, or the active cluster's saved one.
    /// `None` with neither.
    pub(super) fn shown_namespace_filter(&self, cx: &App) -> Option<Vec<String>> {
        match self.open_set_filter(cx) {
            Some(filter) => Some(filter),
            None => self
                .cluster
                .as_deref()
                .map(|c| self.ui_state.namespace_filter(c).to_vec()),
        }
    }

    /// Sets the shown namespace filter. An open set keeps its own with its list. A cluster's
    /// is remembered in `state.toml` and applied to the open list.
    fn set_namespace_filter(&mut self, namespaces: Vec<String>, cx: &mut Context<Self>) {
        if self.sets.is_open() {
            self.set_set_namespaces(namespaces, cx);
            return;
        }
        let Some(cluster) = self.cluster.clone() else {
            return;
        };
        let save = self.ui_state.set_namespace_filter(&cluster, namespaces);
        self.persist(save, cx);
        let filter = self.ui_state.namespace_filter(&cluster).to_vec();
        let id = cluster.clone();
        let core_filter = filter.clone();
        self.model
            .update(cx, |m, _| m.set_namespace_filter(id, core_filter));
        if let Some(list) = &self.list {
            list.update(cx, |list, cx| list.set_namespaces(filter, cx));
        }
        cx.notify();
    }

    fn render_sidebar(
        &self,
        widths: &Layout,
        traffic_lights: Pixels,
        theme: &Theme,
        focused: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let model = self.model.read(cx);
        let sidebar = v_flex()
            .id("cluster-sidebar")
            .key_context(registry::SIDEBAR)
            .track_focus(&self.sidebar_focus);
        let sidebar = Self::bind_sidebar_actions(OnView::new(sidebar, cx))
            .into_element()
            .w(px(widths.clusters))
            .h_full()
            .flex_none()
            .relative()
            .bg(theme.sidebar)
            .text_color(theme.sidebar_foreground)
            .border_r_1()
            .border_color(theme.sidebar_border);

        // Scrolls by itself, so the keyboard cursor can bring a cluster row into view
        // (`Workspace::move_sidebar_cursor`): its rows are its children.
        let mut reveals = Reveals::new(&self.sidebar_blocks, &self.sidebar_scroll);
        let mut list = v_flex()
            .id("cluster-list")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.sidebar_scroll)
            .gap_px()
            .px_1p5()
            .py_1();
        let names = model.names();
        let rows = self.sidebar_rows(&names, cx);
        let cursor = focused
            .then(|| self.cursor_in(&rows, cx))
            .flatten()
            .map(|at| rows[at].info.name.as_str());
        if self.panes.clusters_collapsed {
            let picking = self.sets.picking();
            return sidebar
                .when(traffic_lights > px(0.), |el| {
                    el.child(pane_title("", traffic_lights, theme))
                })
                .child(
                    list.children(watch_gaps::collapsed_markers(model, theme))
                        .children(rows.iter().map(|cluster| {
                            let name = &cluster.info.name;
                            let active = model.active.as_ref() == Some(name);

                            self.render_cluster_dot(
                                name,
                                names.with_real(name),
                                model.sidebar_status(cluster),
                                (active, cursor == Some(name.as_str())),
                                picking.then(|| self.sets.is_picked(name)),
                                theme,
                            )
                        })),
                )
                .children(self.render_show_navigation(true, theme, cx));
        }

        let open_members = sets::sidebar_set_members(self.sets.running.as_ref());
        if let (Some(problem), Some(error)) = (model.settings_problem(), &model.settings_error) {
            let still = model.still_watched_note();
            list = list.child(settings_error_card(problem, error, still.as_deref(), theme));
        }
        if !model.loaded {
            list = list.child(
                div()
                    .px_2()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("Loading kubeconfig…"),
            );
        } else if model.clusters.is_empty() {
            list = list.child(empty_state(model, self.copied_path.as_deref(), theme));
        }
        if rows.is_empty() && !model.clusters.is_empty() {
            list = list.child(
                div()
                    .id("cluster-filter-empty")
                    .px_2()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .aria_label("No clusters match")
                    .child("No clusters match")
                    .test_support(),
            );
        }
        for (index, cluster) in rows.into_iter().enumerate() {
            let is_active = model.active.as_ref() == Some(&cluster.info.name);
            let set_member = open_members
                .as_deref()
                .is_some_and(|members| members.contains(&cluster.info.name.as_str()));
            let status = model.sidebar_status(cluster);
            let pinned = status.pinned;
            let settings_ok = model.settings_error.is_none();
            let protection = (
                model.protection(cluster),
                model.trust(cluster),
                model.writes_paused(cluster),
            );
            let ring = cursor == Some(cluster.info.name.as_str());
            let keep = model.keep_watching(&cluster.info.name).cloned();
            let row = self.render_cluster_row(
                cluster,
                (
                    is_active,
                    ring,
                    set_member,
                    status,
                    self.live_badge(&cluster.info.name, cx),
                ),
                protection,
                (
                    settings_ok,
                    &names,
                    model.cluster_tag(cluster),
                    keep,
                    self.can_disconnect(&cluster.info.name, cx),
                    super::narrow_text::sidebar_subtitle_chars(widths.clusters),
                ),
                theme,
            );
            let row = if self.sets.picking() {
                reveals
                    .block(format!("pick-{}", cluster.info.name), row, cx)
                    .into_any_element()
            } else {
                row
            };
            list = if pinned && index == 0 && !self.sets.picking() {
                list.child(
                    v_flex()
                        .child(
                            div()
                                .px_1p5()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("PINNED"),
                        )
                        .child(row),
                )
            } else {
                list.child(row)
            };
        }
        // With contexts listed the empty state is not drawn, so any configured file that is not
        // there is shown here with the same path row and settings button.
        if !model.clusters.is_empty() {
            let mut missing = model
                .kubeconfig_paths
                .iter()
                .filter(|(_, exists)| !exists)
                .peekable();
            if missing.peek().is_some() {
                let copied = self.copied_path.as_deref();
                list = list.child(
                    v_flex()
                        .key_context(registry::SIDEBAR_BUTTON)
                        .px_2()
                        .pt_2()
                        .gap_1()
                        .children(missing.enumerate().map(|(i, (path, _))| {
                            reveals.block(
                                format!("missing-path-{i}"),
                                searched_path_row(
                                    i,
                                    path,
                                    false,
                                    copied == Some(path.as_path()),
                                    theme,
                                ),
                                cx,
                            )
                        }))
                        .child(reveals.block(
                            "open-paths-settings",
                            open_paths_settings_button(),
                            cx,
                        )),
                );
            }
        }
        let count = model.shadowed.len();
        if count > 0 {
            let model = self.model.clone();
            let warning = theme.warning;
            let warnings = uniform_list("kubeconfig-duplicates", count, move |range, _, cx| {
                let entries = &model.read(cx).shadowed;
                range
                    .filter_map(|i| {
                        entries
                            .get(i)
                            .map(|entry| duplicate_warning(i, entry, warning))
                    })
                    .collect()
            })
            .h(super::text_size::at_base(
                DUPLICATE_HEIGHT * count.min(5) as f32,
            ))
            .w_full()
            .flex_none();
            list = list
                .child(
                    div()
                        .px_2()
                        .pt_2()
                        .text_xs()
                        .text_color(warning)
                        .child(format!("Duplicate kubeconfig names ({count})")),
                )
                .child(warnings);
        }
        for (i, (path, error)) in model.kubeconfig_errors.iter().enumerate() {
            // Only a sanitized summary, here and in the tooltip: the full parse error can quote
            // lines of the file, credentials included.
            let summary = safe_error_summary(error);
            let detail = format!("{}\n{summary}", path.display());
            list = list.child({
                let text = format!("{}: {summary}", display::file_name(path));
                div()
                    .id(SharedString::from(format!("kubeconfig-error-{i}")))
                    .aria_label(text.clone())
                    .aria_description(detail.clone())
                    .px_2()
                    .pt_2()
                    .text_xs()
                    .text_color(theme.danger)
                    .child(text)
                    .tooltip(move |window, cx| Tooltip::new(detail.clone()).build(window, cx))
                    .test_support()
            });
        }
        if let Some(error) = &model.last_error {
            list = list.child(
                div()
                    .px_2()
                    .pt_2()
                    .text_xs()
                    .text_color(theme.danger)
                    .child(error.clone()),
            );
        }

        sidebar
            .pr(px(HANDLE_GUTTER))
            .child(pane_title("CLUSTERS", traffic_lights, theme))
            .when(!self.sets.picking(), |bar| {
                bar.child(
                    div()
                        .key_context(registry::CLUSTER_FILTER)
                        // Esc clears the filter; with nothing in it, Esc leaves it for the rows.
                        .capture_action(cx.listener(|this, _: &Escape, window, cx| {
                            if this.cluster_filter.read(cx).value().is_empty() {
                                window.focus(&this.sidebar_focus, cx);
                                cx.stop_propagation();
                                cx.notify();
                            }
                        }))
                        .px_1p5()
                        .pb_1()
                        .child(
                            Input::new(&self.cluster_filter)
                                .id("cluster-filter")
                                .small(),
                        ),
                )
            })
            .child(self.render_home_entry(theme, cx))
            .child(self.render_recordings_entry(theme))
            .child(self.render_action_log_entry(theme))
            .child(list)
            .children(self.render_show_navigation(false, theme, cx))
            .child(self.render_sets_panel(open_members.as_ref().map(Vec::len), theme, cx))
            .child(self.render_settings_entry(theme))
            .child(pane_handle(
                "clusters-edge",
                Pane::Clusters,
                HandleEdge::Trailing,
            ))
    }

    /// The cue that brings a collapsed navigation pane back, at the sidebar's foot: shown only
    /// while a cluster or set is open and the pane is hidden. A strip button when the sidebar is
    /// collapsed too, a text row otherwise.
    fn render_show_navigation(
        &self,
        compact: bool,
        theme: &Theme,
        cx: &App,
    ) -> Option<impl IntoElement> {
        (self.panes.navigation_collapsed && self.nav_shown(cx)).then(|| {
            let hint = "Show Navigation Pane";
            div()
                .id("show-navigation")
                .aria_label(hint)
                .tooltip(move |window, cx| Tooltip::new(hint).build(window, cx))
                .tooltip_show_delay(SHOW_DELAY)
                .flex_none()
                .flex()
                .items_center()
                .when(compact, |el| el.justify_center().w_full())
                .mx_1p5()
                .px_1p5()
                .py_1()
                .rounded(theme.radius)
                .cursor_pointer()
                .text_xs()
                .text_color(theme.muted_foreground)
                .hover(|el| el.bg(theme.list_hover))
                .on_click(registry::on_click(registry::ToggleNavigation))
                .child(if compact { "»" } else { "» Show navigation" })
                .test_support()
        })
    }

    /// A status marker and its click target in the collapsed sidebar. Its tooltip is the row's:
    /// the name, server and state. While clusters are being chosen for a set, a click chooses
    /// (`picked` is whether this one is), as on the full row.
    fn render_cluster_dot(
        &self,
        name: &str,
        label: String,
        status: SidebarStatus,
        (active, ring): (bool, bool),
        picked: Option<bool>,
        theme: &Theme,
    ) -> impl IntoElement {
        let marker = status.marker(theme);
        let (label, corner) = cluster_dot_problem(label, status.problems, theme);
        let tip = (name.to_owned(), self.model.clone(), self.nav.clone());
        let picking = picked.is_some();
        div()
            .id(SharedString::from(format!("collapsed-cluster-dot-{name}")))
            .aria_label(label)
            .aria_description(status.details)
            .tooltip(move |_, cx| cluster_tooltip(tip.0.clone(), &tip.1, &tip.2, cx))
            .tooltip_show_delay(SHOW_DELAY)
            .w_full()
            .h_6()
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .rounded(theme.radius)
            .border_1()
            .border_color(super::theme::cursor_ring(
                theme,
                ring || picked == Some(true),
            ))
            .when(active || picked == Some(true), |el| {
                el.bg(theme.list_active)
            })
            .when(!active, |el| el.hover(|el| el.bg(theme.list_hover)))
            .on_click({
                let choose = registry::on_click(registry::TogglePickedCluster {
                    cluster: name.to_owned(),
                });
                let select = registry::on_click(SelectCluster {
                    cluster: name.to_owned(),
                });
                move |event: &ClickEvent, window, cx| {
                    if sets::click_chooses(picking, event.modifiers(), cx) {
                        choose(event, window, cx);
                    } else {
                        select(event, window, cx);
                    }
                }
            })
            .relative()
            .child(marker)
            .children(corner)
            .test_support()
    }

    fn render_cluster_row(
        &self,
        cluster: &ClusterSummary,
        (is_active, ring, set_member, status, live): (
            bool,
            bool,
            bool,
            SidebarStatus,
            Option<LiveBadge>,
        ),
        (protection, trust, writes_paused): (Protection, TrustState, bool),
        (settings_ok, names, tag, keep_view, can_disconnect, subtitle_chars): (
            bool,
            &ClusterNames,
            Option<ClusterTag>,
            KeepRowState,
            bool,
            usize,
        ),
        theme: &Theme,
    ) -> AnyElement {
        let name = cluster.info.name.clone();
        let server = cluster.info.server.clone();
        let title = names.of(&name);
        let dot = status
            .marker(theme)
            .id(SharedString::from(format!("cluster-dot-{name}")))
            .flex_none()
            .test_support();
        let SidebarStatus {
            phase,
            coverage,
            problems,
            pinned,
            muted,
            details,
        } = status;
        let keep_badge = keep_view
            .as_ref()
            .and_then(|view| coverage.keep_badge(view, phase.word()));
        let moved = super::clusters::moved_word(&coverage, keep_view.as_ref());
        let state_chip = phase
            .word()
            .map(|word| (word.to_owned(), phase.warning()))
            .or_else(|| moved.map(|word| (word.to_owned(), true)))
            .or_else(|| coverage.state_chip());
        let keep_tip = keep_watching::view_tip(keep_view.as_ref(), false);
        // Kept watching while its background connection can't read it: why comes first, not
        // "watching in the background".
        let keep_tip = match phase {
            super::dashboard::cluster_card::ReadPhase::Starting => {
                super::dashboard::CHECKING_CLUSTER.to_owned()
            }
            super::dashboard::cluster_card::ReadPhase::TimedOut => {
                super::dashboard::START_FAILED.to_owned()
            }
            super::dashboard::cluster_card::ReadPhase::Unavailable => {
                "This cluster cannot be checked.".to_owned()
            }
            _ => keep_tip,
        };
        let keep_tip = match super::home::unreachable_text(&coverage, std::time::Instant::now()) {
            Some(why) if keep_badge.is_some() => {
                let rest = keep_tip
                    .strip_prefix("Watching in the background.")
                    .unwrap_or(&keep_tip)
                    .trim_start();
                format!("Kept watching. {why} {rest}").trim_end().to_owned()
            }
            _ => keep_tip,
        };
        let session_items = keep_watching::session_items(keep_view.as_ref());
        // With a custom name, it starts with the real one: the row always says which cluster.
        let host = cluster.info.server.as_deref().map(shown_host);
        let subtitle = names.subtitle(&name, host.as_deref());
        let shown_subtitle = names.subtitle_fitted(&name, host.as_deref(), subtitle_chars);

        let tip = (name.clone(), self.model.clone(), self.nav.clone());
        let rename = name.clone();
        let model = self.model.clone();
        let control_title = control_name(&title, &name);
        let row = h_flex()
            .id(SharedString::from(format!("cluster-{name}")))
            // Named for assistive technology (and view tests): the short title, then the
            // tooltip's full context, server and state.
            .aria_label(title.clone())
            .aria_description(details)
            .gap_2()
            .px_1p5()
            .py_1()
            .rounded(theme.radius)
            .cursor_pointer()
            // The active cluster's name is drawn in the accent; the row itself stays plain, so
            // the sidebar keeps one filled selection (the open kind).
            .relative()
            .when(!is_active, |el| el.hover(|el| el.bg(theme.list_hover)))
            // The keyboard cursor, while the sidebar has focus.
            // Every row has the border, so the ring moving shifts nothing.
            .border_1()
            .border_color(super::theme::cursor_ring(theme, ring))
            .tooltip(move |_, cx| cluster_tooltip(tip.0.clone(), &tip.1, &tip.2, cx))
            .tooltip_show_delay(SHOW_DELAY)
            // While choosing clusters a click chooses: it must not connect to this one.
            // So does a Cmd-click, which starts choosing.
            .on_click({
                let choose = registry::on_click(registry::TogglePickedCluster {
                    cluster: name.clone(),
                });
                let select = registry::on_click(SelectCluster {
                    cluster: name.clone(),
                });
                let picking = self.sets.picking();
                move |event: &ClickEvent, window, cx| {
                    if sets::click_chooses(picking, event.modifiers(), cx) {
                        choose(event, window, cx);
                    } else {
                        select(event, window, cx);
                    }
                }
            })
            .children(self.render_pick_box(&name))
            .child(dot)
            .when(pinned, |row| {
                row.child(
                    div()
                        .id(SharedString::from(format!("cluster-pin-{name}")))
                        .aria_label("Pinned")
                        .flex_none()
                        .text_color(theme.muted_foreground)
                        .child(Icon::new(FlintIcon::Pin).size_3())
                        .test_support(),
                )
            })
            .when(muted, |row| {
                row.child(
                    div()
                        .id(SharedString::from(format!("cluster-muted-{name}")))
                        .aria_label("Alerts off")
                        .flex_none()
                        .text_color(theme.muted_foreground)
                        .child(Icon::new(FlintIcon::BellOff).size_3())
                        .test_support(),
                )
            })
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        h_flex()
                            .gap_1p5()
                            .min_w_0()
                            .when(set_member, |line| {
                                let label = "Member of the open cluster set";
                                line.child(
                                    theme::status_dot(theme.list_active_border, false)
                                        .id(SharedString::from(format!("cluster-set-mark-{name}")))
                                        .flex_none()
                                        .aria_label(label)
                                        .tooltip(move |window, cx| {
                                            Tooltip::new(label).build(window, cx)
                                        })
                                        .test_support(),
                                )
                            })
                            .child(
                                div()
                                    .min_w_0()
                                    .text_sm()
                                    .line_height(crate::ui::text_size::at_base(18.))
                                    .truncate()
                                    .when(is_active, |el| {
                                        el.text_color(theme.list_highlight_foreground)
                                    })
                                    .child(title),
                            )
                            .when_some(tag, |line, tag| {
                                line.child(cluster_tag::tag_dot(&name, tag, theme))
                            }),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("cluster-server-{name}")))
                            .aria_label(subtitle)
                            .text_xs()
                            .line_height(crate::ui::text_size::at_base(14.))
                            .truncate()
                            .text_color(theme.muted_foreground)
                            // Fitted by part priority (keeping ARN cluster names and host ports
                            // visible); the tooltip has the full context and server.
                            .child(shown_subtitle)
                            .test_support(),
                    )
                    // One chip slot on every row, filled or not, so a row keeps its height as
                    // its cluster connects: the keep-watching badge, else what the connection
                    // is doing.
                    .child(match (keep_badge, state_chip) {
                        (Some(badge), _) => div()
                            .id(SharedString::from(format!("cluster-watching-{name}")))
                            .aria_label(badge.clone())
                            .pt_0p5()
                            .flex()
                            .child(if coverage.watching() && !phase.warning() {
                                Tag::secondary().outline().xsmall().child(badge)
                            } else {
                                Tag::warning().outline().xsmall().child(badge)
                            })
                            .tooltip(move |window, cx| {
                                Tooltip::new(keep_tip.clone()).build(window, cx)
                            })
                            .test_support()
                            .into_any_element(),
                        (None, Some((chip, amber))) => div()
                            .id(SharedString::from(format!("cluster-state-{name}")))
                            .aria_label(chip.clone())
                            .pt_0p5()
                            .flex()
                            .child(if amber {
                                Tag::warning().outline().xsmall().child(chip)
                            } else {
                                Tag::secondary().outline().xsmall().child(chip)
                            })
                            .test_support()
                            .into_any_element(),
                        // Nothing to say: an invisible chip holds the slot's height.
                        (None, None) => div()
                            .id(SharedString::from(format!("cluster-state-{name}")))
                            .pt_0p5()
                            .flex()
                            .invisible()
                            .child(Tag::secondary().outline().xsmall().child("·"))
                            .into_any_element(),
                    })
                    // The sessions open on this cluster: what disconnecting it would end.
                    .when_some(live, |col, LiveBadge { label, tip, failed }| {
                        col.child(
                            // Enter and Space press it, not the row under the sidebar's cursor.
                            div()
                                .key_context(registry::SIDEBAR_BUTTON)
                                .pt_0p5()
                                .flex()
                                .child(
                                    Button::new(SharedString::from(format!("cluster-live-{name}")))
                                        .accessibility_label(format!("{label}: {tip}"))
                                        .outline()
                                        .xsmall()
                                        .when(failed, |button| button.text_color(theme.danger))
                                        .label(label)
                                        .tooltip(tip)
                                        .on_click(registry::on_click_contained(
                                            ShowClusterSessions {
                                                cluster: name.to_string(),
                                            },
                                        )),
                                ),
                        )
                    }),
            )
            .when_some(problems, |row, badge| {
                row.child(badge.element(&name, theme))
            })
            .children(render_lock_button(
                &name,
                &control_title,
                server.is_some(),
                protection,
                &trust,
                settings_ok,
                writes_paused,
            ));
        let row = row.test_support();
        let row = div()
            .id(SharedString::from(format!("cluster-menu-{name}")))
            .w_full()
            .child(row);
        if !settings_ok {
            return row.into_any_element();
        }
        let (has_server, endpoint) = (cluster.info.server.is_some(), cluster.endpoint);
        let listed = cluster.info.grant_server();
        row.context_menu(move |menu, window, cx| {
            let menu = menu.item(PopupMenuItem::new("Rename…").on_click(registry::on_click(
                RenameCluster {
                    cluster: rename.clone(),
                },
            )));
            let menu = menu.item(
                PopupMenuItem::new(if pinned { "Unpin" } else { "Pin to Top" }).on_click(
                    registry::on_click(registry::SetClusterPinned {
                        cluster: rename.clone(),
                        pinned: !pinned,
                    }),
                ),
            );
            if !has_server {
                return menu;
            }
            let menu = menu.item(
                PopupMenuItem::new("Helm Releases…")
                    .on_click(registry::on_click(ShowHelmReleases::of(rename.clone()))),
            );
            // The direction and server this menu was opened on: a click does nothing else.
            let watch = PopupMenuItem::new(keep_watching::button_label(keep_view.as_ref()));
            let menu = menu.item(if keep_watching::click_saves_on(keep_view.as_ref()) {
                watch.on_click(registry::on_click(KeepWatchingCluster {
                    cluster: rename.clone(),
                    server: listed.clone(),
                }))
            } else {
                watch.on_click(registry::on_click(StopWatchingCluster {
                    cluster: rename.clone(),
                }))
            });
            let menu = session_menu(menu, &rename, &session_items);
            let menu = menu.when(can_disconnect, |menu| {
                menu.item(
                    PopupMenuItem::new("Disconnect").on_click(registry::on_click(
                        DisconnectCluster {
                            cluster: rename.clone(),
                        },
                    )),
                )
            });
            let alerts = AlertChoices::of(model.read(cx), &rename);
            let menu = match alerts {
                Some(alerts) => alerts.submenu("Alerts".to_owned(), menu, window, cx),
                None => menu,
            };
            cluster_tag::tag_submenu(menu, rename.clone(), endpoint, tag, window, cx)
        })
        .into_any_element()
    }

    /// The colour strip over the detail pane, from the tag of the cluster its object is in.
    fn detail_tag_strip(&self, theme: &Theme, cx: &App) -> Option<impl IntoElement> {
        let detail = self.detail.as_ref()?.read(cx);
        let summary = self.cluster_summary(&detail.object().cluster, cx)?;
        let tag = self.model.read(cx).cluster_tag(summary)?;
        Some(cluster_tag::tag_strip("detail-cluster-tag", tag, theme))
    }

    fn render_nav_column(
        &self,
        width: f32,
        traffic_lights: Pixels,
        theme: &Theme,
        cx: &App,
    ) -> impl IntoElement {
        v_flex()
            .w(px(width))
            .h_full()
            .flex_none()
            .relative()
            .bg(theme.sidebar)
            .text_color(theme.sidebar_foreground)
            .border_r_1()
            .border_color(theme.sidebar_border)
            .pr(px(HANDLE_GUTTER))
            .child(pane_title("RESOURCES", px(0.), theme).ml(traffic_lights))
            .child(
                // The scrollbar has a column of its own: clear of the rows, and of the resize
                // handle's band at the pane's edge.
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .child(div().flex_1().min_w_0().h_full().child(self.nav.clone()))
                    .child(
                        div()
                            .flex_none()
                            .w(Scrollbar::width())
                            .h_full()
                            .relative()
                            .child(self.nav.read(cx).scrollbar()),
                    ),
            )
            .child(pane_handle(
                "nav-edge",
                Pane::Navigation,
                HandleEdge::Trailing,
            ))
    }

    /// The dock and its resize handle, with room for window controls when maximized beneath them.
    fn render_dock(
        &self,
        window_height: f32,
        under_traffic_lights: bool,
        theme: &Theme,
    ) -> impl IntoElement {
        div()
            .id("dock-pane")
            .w_full()
            .relative()
            // Maximized, it takes what the strips above it leave, so its bottom stays in the
            // window; otherwise it has the height it was given.
            .when(self.dock_maximized, |el| el.flex_1().min_h_0())
            .when(!self.dock_maximized, |el| {
                el.h(px(self.dock_height(window_height))).flex_none()
            })
            .child(self.dock.clone())
            .when(self.dock_maximized && under_traffic_lights, |el| {
                el.pt(px(HEADER_HEIGHT))
            })
            .when(!self.dock_maximized, |el| {
                el.border_t_1()
                    .border_color(theme.border)
                    .pt(px(HANDLE_GUTTER))
                    .child(
                        resize_handle::<DockDrag, DockDrag>("dock-edge", Axis::Vertical)
                            .inside(HandleEdge::Leading)
                            .on_drag(DockDrag, |drag, _, _, cx| {
                                cx.stop_propagation();
                                cx.new(|_| *drag)
                            }),
                    )
            })
            .test_support()
    }

    /// The main area's header: where you are (cluster, kind, namespaces, object), the namespace
    /// filter, and the watch mode.
    fn render_header(
        &self,
        cluster: &ClusterSummary,
        window_width: f32,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let name = cluster.info.name.clone();
        let filter = self.ui_state.namespace_filter(&name).to_vec();
        let list = self.list.as_ref().map(|l| l.read(cx));
        let every_namespace = self.external_secrets_open();
        let overview = self.dashboard.is_some();
        let controls = header_controls(
            &self.model.read(cx).coverage(cluster),
            list,
            every_namespace,
            overview,
        );
        // What the screen shows, not the filter saved for the lists.
        let filter = if every_namespace || overview {
            Vec::new()
        } else {
            filter
        };
        let ns_summary = namespace_button_text(&filter, list.and_then(|l| l.limited_to()));
        let ns_label = namespace_label(&filter, &ns_summary);

        let mut crumbs: Vec<(SharedString, String)> = vec![(
            self.model.read(cx).names().of(&name).into(),
            format!("{name}\n{}", server_text(cluster.info.server.as_deref())),
        )];
        // The namespaces are not a crumb: the namespace filter next to it already shows them.
        if let Some(list) = list {
            crumbs.push((list.label().to_owned().into(), list.kind().to_string()));
        } else if every_namespace {
            crumbs.push((EXTERNAL_SECRETS.into(), EXTERNAL_SECRETS.to_owned()));
        }
        if let Some(detail) = &self.detail {
            let object = detail.read(cx).object();
            let full = match &object.namespace {
                Some(ns) => format!("{ns}/{}", object.name),
                None => object.name.clone(),
            };
            crumbs.push((object.name.clone().into(), full));
        }
        let detail_alone = self.main_panes(cx) == MainPanes::DetailAlone;
        let two_rows = self.header_has_two_rows(window_width, cx);
        let namespaces =
            self.render_namespace_filter(&ns_summary, ns_label, controls.namespaces, cx);
        let keep_watching =
            h_flex()
                .flex_none()
                .gap_0p5()
                .child(self.render_keep_watching(&name, None, cx).disabled(
                    !controls.keep_watching || self.model.read(cx).settings_error.is_some(),
                ))
                .child(self.render_keep_watching_caret(&name, controls.keep_watching, cx))
                // What the session's choice makes of it, apart from what the button does.
                .when_some(
                    keep_watching::session_state(self.model.read(cx).keep_watching(&name)),
                    |el, state| {
                        let tip = self
                            .model
                            .read(cx)
                            .keep_watching(&name)
                            .and_then(keep_watching::session_tip);
                        el.child(
                            div()
                                .id("keep-watching-session-state")
                                .aria_label(state.clone())
                                .px_1()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(state)
                                .when_some(tip, |el, tip| {
                                    el.tooltip(move |window, cx| {
                                        cap_width(Tooltip::new(tip)).build(window, cx)
                                    })
                                    .tooltip_show_delay(SHOW_DELAY)
                                })
                                .test_support(),
                        )
                    },
                );
        let watch_mode = self.render_watch_mode(&name, two_rows, controls.watch_mode, cx);
        let access_mode = self.render_access_mode(cluster, two_rows, theme, cx);
        let status = vec![
            access_mode.into_any_element(),
            namespaces.into_any_element(),
            watch_mode.into_any_element(),
        ]
        .into_iter()
        .chain(
            render_alerts_button(AlertScope::Cluster(name.clone()), cx)
                .map(IntoElement::into_any_element),
        )
        .collect();
        let actions = vec![keep_watching.into_any_element()];
        header_shell(
            header_breadcrumb(crumbs, self.detail.is_some(), theme),
            detail_alone,
            two_rows,
            status,
            actions,
            theme,
        )
    }

    /// The header of a running set: the set and its kind, and the same controls in the same
    /// places as a cluster's header, off because each applies to one cluster.
    pub(super) fn render_set_header(
        &self,
        label: &str,
        kind_label: &str,
        window_width: f32,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let mut crumbs: Vec<(SharedString, String)> = vec![
            (label.to_owned().into(), format!("Set: {label}")),
            (kind_label.to_owned().into(), kind_label.to_owned()),
        ];
        if let Some(detail) = &self.detail {
            let object = detail.read(cx).object();
            crumbs.push((object.name.clone().into(), object.name.clone()));
        }
        let two_rows = self.header_has_two_rows(window_width, cx);
        let controls = set_header_controls(self.set_namespace_filter_shown(cx));
        let default_mode = self.model.read(cx).settings.watch_mode;
        let per_cluster = "Applies to one cluster: select a cluster to change it.";
        let filter = self
            .open_set_filter(cx)
            .filter(|_| !self.external_secrets_open())
            .unwrap_or_default();
        let summary = namespace_summary(&filter);
        let namespaces = self.render_namespace_filter(
            &summary,
            namespace_label(&filter, &summary),
            controls.namespaces,
            cx,
        );
        let keep_watching = Button::new("keep-watching")
            .xsmall()
            .outline()
            .label(keep_watching::toggle_label(
                KeepWatching::Off,
                BackgroundSignIn::NotNeeded,
            ))
            .disabled(!controls.keep_watching)
            .tooltip(per_cluster);
        let watch_mode = Button::new("watch-mode")
            .xsmall()
            .ghost()
            // As a cluster on the default shows it, so the slot keeps its width.
            .label(if two_rows {
                watch_mode_short_label(default_mode)
            } else {
                watch_mode_label(default_mode)
            })
            .disabled(!controls.watch_mode)
            .tooltip(per_cluster);
        let status = vec![namespaces.into_any_element(), watch_mode.into_any_element()]
            .into_iter()
            .chain(
                render_alerts_button(AlertScope::Set(self.set_alert_members(cx)), cx)
                    .map(IntoElement::into_any_element),
            )
            .collect();
        let actions = vec![keep_watching.into_any_element()];
        header_shell(
            header_breadcrumb(crumbs, self.detail.is_some(), theme),
            // Back is the cluster view's: a set keeps its own panes.
            false,
            two_rows,
            status,
            actions,
            theme,
        )
    }

    /// The overview's keep-watching toggle, saying what it would do and any state to act on.
    /// `member` names a set member's copy of it, which needs ids of its own.
    pub(super) fn render_keep_watching(
        &self,
        cluster: &str,
        member: Option<&str>,
        cx: &Context<Self>,
    ) -> Button {
        let model = self.model.read(cx);
        let view = model.keep_watching(cluster);
        let settings_ok = model.settings_error.is_none();
        Button::new(member_id("keep-watching", member))
            .xsmall()
            .outline()
            .label(keep_watching::button_label(view))
            .tooltip(keep_watching::view_tip(view, true))
            .disabled(!settings_ok)
            .on_click(registry::on_click(ToggleKeepWatching {
                cluster: cluster.to_owned(),
            }))
    }

    /// The caret beside the overview's keep-watching toggle: keep watching for this session only,
    /// or use the saved setting again ([`keep_watching::session_items`]). Nothing is written.
    fn render_keep_watching_caret(
        &self,
        cluster: &str,
        enabled: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let items = keep_watching::session_items(self.model.read(cx).keep_watching(cluster));
        let cluster = cluster.to_owned();
        Button::new("keep-watching-session")
            .accessibility_label("Keep watching for this session only")
            .icon(IconName::ChevronDown)
            .xsmall()
            .outline()
            .tooltip("Keep watching for this session only")
            .disabled(!enabled)
            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                session_menu(menu, &cluster, &items)
            })
    }

    /// The overview's toggle for running this cluster's sign-in command in the background, naming
    /// the command. None for a credential that runs nothing.
    fn render_background_sign_in(
        &self,
        cluster: &str,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        self.dashboard.as_ref()?;
        self.background_sign_in_row(cluster, None, None, theme, cx)
    }

    /// The background sign-in toggle of `cluster` and the command it names, after `lead`.
    /// `member` names a set member's copy of it, which needs ids of its own. None for a
    /// credential that runs nothing.
    pub(super) fn background_sign_in_row(
        &self,
        cluster: &str,
        member: Option<&str>,
        lead: Option<AnyElement>,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let view = self.model.read(cx).keep_watching(cluster)?.clone();
        if view.sign_in == BackgroundSignIn::NotNeeded {
            return None;
        }
        let enabled =
            keep_watching::sign_in_enabled(view.status, view.sign_in, view.refusal.is_some());
        let model = self.model.clone();
        let workspace = cx.weak_entity();
        let name = cluster.to_owned();
        let shown = view.shown_sign_in;
        let toggle = Switch::new(member_id("background-sign-in", member))
            .small()
            .accessibility_label(format!("{} for {cluster}", keep_watching::SIGN_IN_LABEL))
            .checked(view.sign_in == BackgroundSignIn::On)
            .disabled(!enabled)
            .label(keep_watching::SIGN_IN_LABEL)
            .tooltip(keep_watching::sign_in_tip(view.status, view.sign_in))
            // Deliberately not a registered action: consent comes from this control alone, never
            // from the command palette, a key binding or automation.
            .on_change(move |wanted, window, cx| {
                if !*wanted {
                    // Off asks first when it ends port forwards (#1099); only Cancel keeps it on.
                    let asked = workspace.update(cx, |ws, cx| {
                        let none = forwards::Confirmed::none();
                        ws.turn_off_background_sign_in(&name, &none, window, cx);
                    });
                    if asked.is_err() {
                        model.update(cx, |m, _| m.revoke_background_sign_in(name.clone()));
                    }
                    return;
                }
                if shown.is_none() {
                    return;
                }
                model.update(cx, |m, cx| {
                    m.turn_background_sign_in(name.clone(), shown, cx);
                });
            });
        let command = view.command.map(|command| {
            div()
                .id(member_id("background-sign-in-command", member))
                .min_w_0()
                .truncate()
                .text_xs()
                .font_family(theme.mono_font_family.clone())
                .text_color(theme.muted_foreground)
                .child(display::single_line(&command).to_string())
                .test_support()
        });
        Some(
            h_flex()
                .id(member_id("background-sign-in-row", member))
                .w_full()
                .flex_none()
                .px_3()
                .py_1()
                .gap_3()
                .border_b_1()
                .border_color(theme.border)
                .children(lead)
                .child(
                    div()
                        .flex_none()
                        .when(member.is_none(), |el| el.track_focus(&self.sign_in_focus))
                        .child(toggle),
                )
                .children(command)
                .test_support()
                .into_any_element(),
        )
    }

    /// The active cluster's access mode, in words, from the same check the sidebar's lock shows.
    /// Modes that allow writes get a filled, bold badge. Changing the mode stays on the lock.
    /// `compact` shortens the words drawn; the accessible name and tooltip keep the whole mode.
    fn render_access_mode(
        &self,
        cluster: &ClusterSummary,
        compact: bool,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let model = self.model.read(cx);
        let protection = model.protection(cluster);
        // Checked first: whatever the protection, the core refuses writes on this definition.
        let paused = model.writes_paused(cluster);
        let tip = if paused {
            WRITES_PAUSED_TIP.to_owned()
        } else {
            protection_text(
                protection,
                &model.trust(cluster),
                cluster.info.server.as_deref(),
            )
        };
        let text = if paused {
            WRITES_PAUSED
        } else {
            access_mode_text(protection)
        };
        let short = if paused {
            WRITES_PAUSED
        } else {
            access_mode_short_text(protection)
        };
        let (icon, writable) = match protection {
            _ if paused => (FlintIcon::Lock, false),
            Protection::Protected => (FlintIcon::Lock, false),
            Protection::Local | Protection::Unlocked => (FlintIcon::LockOpen, true),
            Protection::Trusted => (FlintIcon::ShieldCheck, true),
        };
        let color = if writable {
            theme.warning
        } else {
            theme.muted_foreground
        };
        h_flex()
            .id("access-mode")
            .aria_label(text)
            .test_support()
            .flex_none()
            .items_center()
            .gap_1()
            .px_1p5()
            .rounded(theme.radius)
            .border_1()
            .border_color(color.opacity(if writable { 0.7 } else { 0.3 }))
            .when(writable, |el| el.bg(color.opacity(0.12)).font_semibold())
            .text_xs()
            .text_color(color)
            .child(Icon::new(icon).xsmall())
            .child(if compact { short } else { text })
            .tooltip(move |window, cx| cap_width(Tooltip::new(tip.clone())).build(window, cx))
            .tooltip_show_delay(SHOW_DELAY)
    }

    fn render_namespace_filter(
        &self,
        summary: &str,
        label: String,
        enabled: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let this = cx.weak_entity();
        let input = self.namespace_input.clone();
        let on_open = this.clone();
        let picker = self.namespace_picker_focus.clone();
        let button = self.namespace_button_focus.clone();
        let list_scroll = self.namespace_list_scroll.clone();
        let kept = if self.sets.is_open() {
            "kept while this set is open"
        } else {
            "remembered per cluster"
        };
        let tooltip_head = if label.starts_with("Namespace: ") {
            format!("Namespace: {summary}")
        } else {
            summary.to_owned()
        };
        Popover::new("namespace-filter")
            .anchor(Anchor::TopRight)
            .track_focus(&picker)
            .open(self.namespace_popover_open && enabled)
            // After the change in hand: it may come while the workspace is being updated (the
            // palette dismissing it).
            .on_open_change(move |open, _, cx| {
                let (open, this) = (*open, on_open.clone());
                cx.defer(move |cx| {
                    let _ = this.update(cx, |ws, cx| {
                        if ws.namespace_popover_open != open {
                            ws.namespace_popover_open = open;
                            cx.notify();
                        }
                    });
                });
            })
            .trigger(
                Button::new("namespace-filter-button")
                    .xsmall()
                    .outline()
                    .label(label)
                    .disabled(!enabled)
                    // The label is cut to a few characters, so the watch mode button beside it
                    // stays on screen at the minimum width (UP-33). The accessible name and the
                    // tooltip keep the whole name.
                    .accessibility_label(summary.to_owned())
                    .track_focus(&self.namespace_button_focus)
                    .tab_stop(false)
                    .tooltip(if self.dashboard.is_some() {
                        format!("{tooltip_head}\n{OVERVIEW_NAMESPACES}")
                    } else if self.external_secrets_open() {
                        format!("{tooltip_head}\n{EVERY_NAMESPACE}")
                    } else {
                        format!("{tooltip_head}\nFilter by namespace ({kept})")
                    }),
            )
            .content(move |_, window, cx| {
                // Just opened: its controls have tab stops once this frame is drawn.
                if picker.is_focused(window) {
                    let picker = picker.clone();
                    window.defer(cx, move |window, cx| {
                        if picker.is_focused(window) {
                            cycle_focus_within(&picker, true, window, cx);
                        }
                    });
                }
                let theme = cx.theme().clone();
                let Some(this) = this.upgrade() else {
                    return v_flex();
                };
                let ws = this.read(cx);
                let filter = ws.shown_namespace_filter(cx).unwrap_or_default();
                // Show filtered namespaces even before (or after) they are listed.
                let mut names = ws.namespace_names();
                names.extend(filter.iter().cloned());
                let names = ui_state::normalize(names);
                let denied = matches!(ws.namespaces_state, SyncState::Failed { .. });
                let empty_text = if ws.sets.is_open() {
                    "No objects listed in a namespace yet. Type the ones you use below."
                } else if denied {
                    "You may not list namespaces on this cluster. Type the ones you use below."
                } else {
                    "Loading namespaces…"
                };
                let back = button.clone();
                v_flex()
                    .track_focus(&picker)
                    .key_context(registry::NAMESPACE_PICKER)
                    // Focus moves first, so the popover's own Cancel, next, leaves it there. The
                    // workspace may be mid-update here (the palette dismissing the picker).
                    .on_action(move |_: &Cancel, window, cx| {
                        back.focus(window, cx);
                        cx.propagate();
                    })
                    .w(px(260.))
                    .gap_1()
                    .child(
                        Checkbox::new("ns-all")
                            .label("All namespaces")
                            .checked(filter.is_empty())
                            .on_click(registry::on_click(ShowAllNamespaces)),
                    )
                    .child(div().h_px().bg(theme.border))
                    .child(
                        v_flex()
                            .id("ns-list")
                            .max_h(px(360.))
                            .overflow_y_scroll()
                            .track_scroll(&list_scroll)
                            // Out by the rows' padding, so they line up with the controls around.
                            .mx(-NAMESPACE_RING_ROOM)
                            .when(names.is_empty(), |el| {
                                el.child(
                                    div()
                                        .id("ns-empty")
                                        .p(NAMESPACE_RING_ROOM)
                                        .text_sm()
                                        .text_color(theme.muted_foreground)
                                        .child(empty_text),
                                )
                            })
                            .children(names.into_iter().enumerate().map(|(row, ns)| {
                                let checked = filter.contains(&ns);
                                let mut context = KeyContext::default();
                                context.set(NAMESPACE_ROW, row.to_string());
                                div().key_context(context).p(NAMESPACE_RING_ROOM).child(
                                    Checkbox::new(SharedString::from(format!("ns-{ns}")))
                                        .label(ns.clone())
                                        .checked(checked)
                                        .on_click(registry::on_click(ToggleNamespace {
                                            namespace: ns,
                                        })),
                                )
                            }))
                            .test_support(),
                    )
                    .child(div().h_px().bg(theme.border))
                    .child(Input::new(&input).id("ns-add").small())
            })
    }

    /// Whether the header shows the namespace filter now.
    fn namespace_filter_shown(&self, cx: &App) -> bool {
        if self.sets.is_open() {
            return self.set_namespace_filter_shown(cx);
        }
        let model = self.model.read(cx);
        model.active_cluster().is_some_and(|cluster| {
            header_controls(
                &self.model.read(cx).coverage(cluster),
                self.list.as_ref().map(|l| l.read(cx)),
                self.external_secrets_open(),
                self.dashboard.is_some(),
            )
            .namespaces
        })
    }

    /// Moves focus to the picker's next or previous control, and scrolls a row into view.
    pub(super) fn move_in_namespace_picker(
        &mut self,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cycle_focus_within(&self.namespace_picker_focus, forward, window, cx);
        let row = window
            .context_stack()
            .iter()
            .rev()
            .find_map(|context| context.get(NAMESPACE_ROW)?.parse().ok());
        if let Some(row) = row {
            self.namespace_list_scroll.scroll_to_item(row);
            cx.notify();
        }
    }

    /// A dialog closes the picker, which is drawn above everything. Once the dialog is gone,
    /// focus returns to the button, or to the workspace if the button is no longer shown.
    ///
    /// The dialog gives focus back to what had it, at once or after its closing delay, so a
    /// hidden picker control that gets it then is sent on to the same place.
    fn sync_namespace_picker_with_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if gpui_kit::component::WindowExt::has_active_dialog(window, cx) {
            if self.namespace_popover_open {
                self.namespace_popover_open = false;
                self.namespace_focus_after_dialog = PickerDialogFocus::DialogOpen;
            }
            return;
        }
        if self.namespace_popover_open {
            self.namespace_focus_after_dialog = PickerDialogFocus::Settled;
            return;
        }
        let move_focus = match self.namespace_focus_after_dialog {
            PickerDialogFocus::Settled => false,
            PickerDialogFocus::DialogOpen => {
                self.namespace_focus_after_dialog = PickerDialogFocus::Restoring;
                true
            }
            PickerDialogFocus::Restoring => {
                self.namespace_picker_focus.is_focused(window)
                    || self
                        .namespace_input
                        .read(cx)
                        .focus_handle(cx)
                        .is_focused(window)
            }
        };
        if move_focus {
            let target = if self.namespace_filter_shown(cx) {
                self.namespace_button_focus.clone()
            } else {
                self.focus.clone()
            };
            // After this draw: a focus change during one schedules no frame.
            window.defer(cx, move |window, cx| window.focus(&target, cx));
        }
    }

    /// The watch mode switch: this cluster's override, and the global default (ADR-0008).
    /// `compact` draws a short label; the accessible name and tooltip keep the whole mode.
    fn render_watch_mode(
        &self,
        cluster: &str,
        compact: bool,
        enabled: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let settings = self.model.read(cx).settings.clone();
        let effective = settings.watch_mode_for(cluster);
        let label = watch_mode_label(effective);
        let model = self.model.clone();
        let cluster = cluster.to_owned();
        let settings_ok = self.model.read(cx).settings_error.is_none();
        Button::new("watch-mode")
            .xsmall()
            .ghost()
            .label(if compact {
                watch_mode_short_label(effective)
            } else {
                label
            })
            .accessibility_label(label)
            .disabled(!settings_ok || !enabled)
            .tab_stop(false)
            .tooltip(format!(
                "{label}\nAll kinds watches every kind and folds unused kinds in the navigation. On view shows the full navigation and watches open views and problem kinds."
            ))
            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, cx| {
                let settings = model.read(cx).settings.clone();
                let own = settings.cluster_watch_mode.get(&cluster).copied();
                let global = settings.watch_mode;
                menu.label("This cluster")
                    .item(
                        PopupMenuItem::new(format!("Use the default ({})", mode_name(global)))
                            .checked(own.is_none())
                            .on_click(registry::on_click(UseDefaultWatchMode)),
                    )
                    .item(
                        PopupMenuItem::new("All kinds")
                            .checked(own == Some(WatchMode::All))
                            .on_click(registry::on_click(WatchAllKinds)),
                    )
                    .item(
                        PopupMenuItem::new("On view")
                            .checked(own == Some(WatchMode::OnView))
                            .on_click(registry::on_click(WatchOpenViewsOnly)),
                    )
                    .separator()
                    .label("Default for all clusters")
                    .item(
                        PopupMenuItem::new("All kinds")
                            .checked(global == WatchMode::All)
                            .on_click(registry::on_click(DefaultWatchAllKinds)),
                    )
                    .item(
                        PopupMenuItem::new("On view")
                            .checked(global == WatchMode::OnView)
                            .on_click(registry::on_click(DefaultWatchOpenViewsOnly)),
                    )
            })
    }

    /// The detail pane's width: as dragged, but narrower when the window is, so the list keeps
    /// [`MIN_LIST_WIDTH`] (a remembered width from a wider window would squeeze it).
    fn detail_width(&self, window_width: f32, cx: &App) -> f32 {
        layout(&self.panes, window_width, self.nav_shown(cx), true).detail
    }

    /// The pane widths as shown now, with the panes that are showing. Only a split has a detail
    /// pane beside the list: a detail shown alone fills the main area, so the sidebar keeps its
    /// width and its rows can still be told apart.
    fn layout(&self, window_width: f32, cx: &App) -> Layout {
        layout(
            &self.panes,
            window_width,
            self.nav_shown(cx),
            self.detail_beside(cx),
        )
    }

    /// Whether the detail takes room beside the list: not while a right-click's menu is open
    /// on the list, which would reflow under it.
    fn detail_beside(&self, cx: &App) -> bool {
        !self.dock_maximized
            && self.detail.is_some()
            && self.main_panes(cx) == MainPanes::Split
            && !self.detail_hidden_by_menu(cx)
    }

    /// Whether a right-click's open menu keeps the detail it opened out of the layout, on the
    /// running set's list or the active cluster's list.
    fn detail_hidden_by_menu(&self, cx: &App) -> bool {
        self.right_selected
            && self
                .sets
                .running
                .as_ref()
                .map(|r| r.list.read(cx).has_open_row_menu())
                .unwrap_or_else(|| {
                    self.list
                        .as_ref()
                        .is_some_and(|l| l.read(cx).has_open_row_menu())
                })
    }

    /// Whether the active cluster or open set provides a navigation pane, which can be collapsed.
    fn nav_shown(&self, cx: &App) -> bool {
        self.model.read(cx).active_cluster().is_some() || self.sets.is_open()
    }

    /// Whether the main header puts its controls on a second row in a window this wide.
    fn header_has_two_rows(&self, window_width: f32, cx: &App) -> bool {
        header_needs_two_rows(self.main_width(window_width, cx))
    }

    /// The main area's width in a window this wide.
    fn main_width(&self, window_width: f32, cx: &App) -> f32 {
        let widths = self.layout(window_width, cx);
        window_width - widths.clusters - widths.navigation
    }

    /// What the main area shows of the list and the open detail. A failed connection shows
    /// neither, so there is nothing to go Back from.
    fn main_panes(&self, cx: &App) -> MainPanes {
        let stopped = self
            .model
            .read(cx)
            .active_coverage()
            .is_some_and(|coverage| connection_stopped(&coverage));
        if !self.narrow || self.detail.is_none() || self.list.is_none() || stopped {
            MainPanes::Split
        } else if self.list_in_front {
            MainPanes::ListAlone
        } else {
            MainPanes::DetailAlone
        }
    }

    /// Brings the detail in front of the list in a narrow window, for an action on it that runs.
    fn show_detail_in_front(&mut self, cx: &App) {
        if self.shown_detail(cx).is_ok() {
            self.list_in_front = false;
        }
    }

    /// Brings the list in front of the detail, which stays open with its selection.
    fn back_to_list(&mut self, _: &BackToList, window: &mut Window, cx: &mut Context<Self>) {
        // A key reaches this without the registry's guard.
        if self.main_panes(cx) != MainPanes::DetailAlone {
            cx.propagate();
            return;
        }
        self.navigated(cx);
        self.list_in_front = true;
        if let Some(list) = &self.list {
            let focus = list.read(cx).focus_handle().clone();
            window.focus(&focus, cx);
        }
        // The detail's YAML field, if it had focus: it is no longer drawn.
        release_unfocused_input(window, cx);
        cx.notify();
    }

    /// Follows the window's width, and moves focus off a pane the narrow layout no longer draws
    /// (the selected row takes focus when clicked, for one), so the keys keep working.
    fn sync_narrow_layout(
        &mut self,
        window_width: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.narrow = too_narrow_for_split(&self.panes, window_width, self.nav_shown(cx));
        self.right_press = false;
        if self.detail.is_some() {
            self.menu_row_pending = false;
        }
        if !self.narrow || (self.detail.is_none() && !self.menu_row_pending) {
            self.list_in_front = false;
        }
        if self.dock_maximized {
            return;
        }
        let (Some(list), Some(detail)) = (&self.list, &self.detail) else {
            return;
        };
        let list = list.read(cx).focus_handle().clone();
        let detail = detail.read(cx).focus_handle().clone();
        let dialog = gpui_kit::component::WindowExt::has_active_dialog(window, cx);
        if !dialog {
            let hidden_in = if list.contains_focused(window, cx) {
                Some(MainPanes::DetailAlone)
            } else if detail.contains_focused(window, cx) {
                Some(MainPanes::ListAlone)
            } else {
                None
            };
            if let (Some(hidden_in), Some(focused)) = (hidden_in, window.focused(cx)) {
                self.pane_focus = Some((focused.downgrade(), hidden_in));
            }
        }
        let panes = self.main_panes(cx);
        let (hidden, shown) = match panes {
            MainPanes::Split => return,
            MainPanes::DetailAlone => (list, detail),
            MainPanes::ListAlone => (detail, list),
        };
        // A dialog gave focus back to a control of a pane hidden while it was open: no longer
        // drawn, it is not found inside the pane.
        let restored_hidden = !dialog
            && self
                .pane_focus
                .as_ref()
                .is_some_and(|(focused, hidden_in)| {
                    *hidden_in == panes && focused.upgrade().is_some_and(|f| f.is_focused(window))
                });
        if hidden.contains_focused(window, cx) || restored_hidden {
            // After this draw: a focus change during one schedules no frame.
            window.defer(cx, move |window, cx| {
                window.focus(&shown, cx);
                release_unfocused_input(window, cx);
            });
        }
    }

    fn render_main(&self, window_width: f32, theme: &Theme, cx: &Context<Self>) -> AnyElement {
        if let Some(recordings) = self.render_recordings() {
            return recordings;
        }
        if let Some(action_log) = self.render_action_log() {
            return action_log;
        }
        if self.home.open
            && let Some(home) = self.render_home(cx)
        {
            return home;
        }
        if let Some(set_view) = self.render_set_view(window_width, theme, cx) {
            return set_view;
        }
        if let Some(detail) = self.edit_shown_alone(cx) {
            // The pane's own header belongs to the detail view, so a strip over the top edge
            // drags the window, as with no cluster. It is drawn first: the header's buttons sit
            // above it and take their presses before it sees them.
            return div()
                .id("held-edit-pane")
                .flex_1()
                .min_w_0()
                .h_full()
                .relative()
                .child(
                    super::theme::moves_window(div())
                        .absolute()
                        .top_0()
                        .left_0()
                        .w_full()
                        .h(px(HEADER_HEIGHT)),
                )
                .child(detail)
                .children(self.detail_tag_strip(theme, cx))
                .test_support()
                .into_any_element();
        }
        let model = self.model.read(cx);
        if model.nothing_listed() {
            let text = no_contexts_text(
                model.kubeconfig_env.as_deref(),
                !model.kubeconfig_errors.is_empty(),
            );
            return centered(
                v_flex()
                    .id("main-no-contexts")
                    .gap_2()
                    .max_w(px(520.))
                    .child(div().text_lg().child(text.title))
                    .children(text.lines.into_iter().map(|line| {
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(line)
                    }))
                    .child(
                        Button::new("main-kubeconfig-paths")
                            .label("Add Kubeconfig in Settings…")
                            .on_click(registry::on_click(ShowSettingsSection {
                                section: super::settings_view::Section::Paths,
                            })),
                    )
                    .test_support(),
            );
        }
        let Some(cluster) = model.active_cluster().cloned() else {
            // On launch: the fleet home screen, which connects nothing.
            return self.render_home(cx).unwrap_or_else(|| centered(div()));
        };
        let coverage = model.coverage(&cluster);
        let waiting_for = model.waiting_phrase(&cluster, &coverage);
        let dashboard = self
            .dashboard
            .as_ref()
            .filter(|_| !connection_stopped(&coverage));
        // The cluster's own connection being made, even while a kept feed already reads it: its
        // progress and Cancel stay over the overview.
        let overview_notice = dashboard
            .filter(|_| matches!(cluster.state, ConnectionState::Connecting))
            .and_then(|_| {
                connection_progress::connecting_notice(
                    &cluster,
                    model.active_progress(),
                    waiting_for.as_deref(),
                    theme,
                )
            });
        let external_secrets = self
            .external_secrets
            .as_ref()
            .filter(|_| !connection_stopped(&coverage));
        let content: AnyElement = match (&self.list, &coverage) {
            _ if external_secrets.is_some() => div()
                .flex_1()
                .min_h_0()
                .children(external_secrets.cloned())
                .into_any_element(),
            _ if dashboard.is_some() => div()
                .flex_1()
                .min_h_0()
                .children(dashboard.map(|(view, _)| view.clone()))
                .into_any_element(),
            // A failed connection stops the watches; say why instead of an endless "Loading".
            (Some(_), coverage)
                if !connection_stopped(coverage)
                    && self.main_panes(cx) == MainPanes::DetailAlone =>
            {
                h_flex()
                    .id("detail-alone-pane")
                    .flex_1()
                    .min_h_0()
                    .children(self.detail.clone().map(|detail| {
                        div()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .relative()
                            .child(detail)
                            .children(self.detail_tag_strip(theme, cx))
                    }))
                    .test_support()
                    .into_any_element()
            }
            (Some(list), coverage) if !connection_stopped(coverage) => h_flex()
                .flex_1()
                .min_h_0()
                .child(div().flex_1().min_w_0().h_full().child(list.clone()))
                .when_some(
                    self.detail.clone().filter(|_| self.detail_beside(cx)),
                    |el, detail| {
                        el.child(
                            div()
                                .w(px(self.detail_width(window_width, cx)))
                                .h_full()
                                .flex_none()
                                .relative()
                                .border_l_1()
                                .border_color(theme.border)
                                .pl(px(HANDLE_GUTTER))
                                .child(detail)
                                .children(self.detail_tag_strip(theme, cx))
                                .child(pane_handle(
                                    "detail-edge",
                                    Pane::Detail,
                                    HandleEdge::Leading,
                                )),
                        )
                    },
                )
                .into_any_element(),
            // Its kinds come from its own connection: until it is made, its progress shows.
            // Paused with its connection up: its kinds stay to pick, writes refused.
            (None, coverage)
                if (coverage.watching() || coverage.paused_connected())
                    && matches!(cluster.state, ConnectionState::Connected(_)) =>
            {
                centered(
                    v_flex()
                        .gap_1()
                        .items_center()
                        .child(div().text_sm().child(match &cluster.state {
                            ConnectionState::Connected(version) => format!(
                                "Connected. Kubernetes {} ({})",
                                version.git_version, version.platform
                            ),
                            _ => String::new(),
                        }))
                        .child(
                            div()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child("Pick a kind in the navigation."),
                        ),
                )
            }
            (_, Coverage::Paused { connected: false }) => centered(
                v_flex()
                    .id("connection-waiting")
                    .aria_label(state_label(&ConnectionState::AwaitingConfirmation))
                    .test_support()
                    .gap_1()
                    .max_w(px(640.))
                    .child(div().child(state_label(&ConnectionState::AwaitingConfirmation)))
                    .child(div().text_sm().text_color(theme.muted_foreground).child(
                        "A kubeconfig file that may define this cluster can't be read. \
                                 Flint connects once it can.",
                    )),
            ),
            (_, Coverage::Failed(message)) => centered(
                v_flex()
                    .gap_1()
                    .max_w(px(640.))
                    .child(div().text_color(theme.danger).child("Connection failed"))
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(message.to_string()),
                    )
                    .children(connection_progress::retry_notice(
                        model.active_progress(),
                        theme,
                    ))
                    .child(
                        div()
                            .pt_2()
                            .child(theme::retry_button("connection-retry", RetryConnection)),
                    ),
            ),
            _ => centered(connection_progress::connecting(
                &cluster,
                model.active_progress(),
                waiting_for.as_deref(),
                theme,
            )),
        };
        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(self.render_header(&cluster, window_width, theme, cx))
            .children(self.render_background_sign_in(&cluster.info.name, theme, cx))
            .children(self.server_moves.moved().map(|moved| {
                let text = repointed_text(&model.names().with_real(&cluster.info.name), moved);
                notice("context-repointed", text.clone(), theme.warning)
                    .aria_label(text)
                    .test_support()
            }))
            .children(overview_notice)
            .child(content)
            .into_any_element()
    }
}

/// Whether `kind` (`plural` or `plural.group`) is in a group `discovery` could not vouch for, so
/// its absence proves nothing.
fn may_still_be_discovered(discovery: &flint_core::ClusterDiscovery, kind: &str) -> bool {
    let group = kind.split_once('.').map_or("", |(_, group)| group);
    discovery.incomplete_groups.iter().any(|g| g == group)
}

fn cluster_dot_problem(
    label: String,
    problems: Option<ProblemBadge>,
    theme: &Theme,
) -> (String, Option<Div>) {
    let Some(badge) = problems else {
        return (label, None);
    };
    // Hollow when nothing was found and not everything was checked.
    let corner = super::theme::status_dot(badge.color(theme), !badge.partial_only())
        .absolute()
        .top(px(2.))
        .right(px(2.));
    (format!("{label}, {}", badge.label()), Some(corner))
}

/// A side pane's title. On macOS it matches the height of the main header and moves the window.
/// The sidebar leaves the row for the traffic lights when they are visible.
fn pane_title(title: &'static str, traffic_lights: Pixels, theme: &Theme) -> Div {
    let row = div()
        .px_3()
        .text_xs()
        .text_color(theme.muted_foreground)
        .when(traffic_lights == px(0.), |el| el.child(title));
    if cfg!(target_os = "macos") {
        super::theme::moves_window(row)
            .flex()
            .flex_none()
            .items_center()
            .h(px(HEADER_HEIGHT))
    } else {
        row.pt_3().pb_1()
    }
}

/// What a cluster's protection is, in its row's tooltip.
pub(super) fn protection_text(
    protection: Protection,
    trust: &TrustState,
    server: Option<&str>,
) -> String {
    let text = match protection {
        Protection::Protected => "Protected: read-only in Flint until you unlock or trust it",
        Protection::Local => "On this machine: unlocked",
        Protection::Unlocked => "Unlocked until Flint quits",
        Protection::Trusted => "Trusted: unlocked across restarts",
    };
    match trust {
        TrustState::ServerChanged { trusted_server } if protection != Protection::Trusted => {
            let trusted = changed_from(server, trusted_server);
            format!("{text}. Cluster changed: trusted at {trusted}, now points elsewhere")
        }
        _ => text.to_owned(),
    }
}

/// `menu` with `items` ([`keep_watching::session_items`]) for `cluster`, each a registered action.
fn session_menu(menu: PopupMenu, cluster: &str, items: &[keep_watching::SessionItem]) -> PopupMenu {
    use keep_watching::SessionItem;
    items.iter().fold(menu, |menu, item| {
        let cluster = cluster.to_owned();
        let entry = PopupMenuItem::new(item.label());
        menu.item(match item {
            SessionItem::KeepForSession => {
                entry.on_click(registry::on_click(KeepWatchingForSession { cluster }))
            }
            SessionItem::StopForSession => {
                entry.on_click(registry::on_click(StopWatchingForSession { cluster }))
            }
            SessionItem::UseSaved => {
                entry.on_click(registry::on_click(UseSavedKeepWatching { cluster }))
            }
        })
    })
}

/// A cluster as its row's controls name it: the title, then the full context when the title is
/// not the context, since two contexts can share a title. The context is quoted and escaped, so
/// no context or title can be written to read as another cluster's name.
/// `base`, or for a set member's copy of a control, `base-<member>`.
fn member_id(base: &'static str, member: Option<&str>) -> SharedString {
    match member {
        Some(member) => format!("{base}-{member}").into(),
        None => base.into(),
    }
}

fn control_name(title: &str, context: &str) -> String {
    let shown = flint_core::display::single_line(title);
    if title == context && !context.contains('"') {
        shown
    } else {
        format!("{shown} (context {context:?})")
    }
}

/// The header's words for a cluster's access mode.
fn access_mode_text(protection: Protection) -> &'static str {
    match protection {
        Protection::Protected => "Read-only",
        Protection::Local => "Local: writable",
        Protection::Unlocked => "Unlocked: writable",
        Protection::Trusted => "Trusted: writable",
    }
}

/// The access mode while the core refuses writes on a definition it can't confirm yet.
const WRITES_PAUSED: &str = "Writes paused";

pub(super) const WRITES_PAUSED_TIP: &str =
    "Writes are paused until Flint can read your kubeconfig files and confirm this cluster";

/// Why a write or a new shell cannot start on a cluster whose writes are paused.
fn writes_paused_reason(cluster: &str) -> String {
    format!("a kubeconfig file can't be read, so writes and new shells on {cluster} are paused")
}

/// The access mode on a narrow header's second row: still tells every mode apart.
fn access_mode_short_text(protection: Protection) -> &'static str {
    match protection {
        Protection::Protected => "Read-only",
        Protection::Local => "Local",
        Protection::Unlocked => "Unlocked",
        Protection::Trusted => "Trusted",
    }
}

/// The accessible name of a cluster's lock button: which cluster, and its protection now.
fn lock_label(title: &str, protection: Protection) -> String {
    let state = match protection {
        Protection::Protected => "protected, read-only",
        Protection::Local => "on this machine, unlocked",
        Protection::Unlocked => "unlocked until Flint quits",
        Protection::Trusted => "trusted, unlocked across restarts",
    };
    format!("Lock for {title}: {state}")
}

/// An entry of a cluster's lock menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LockEntry {
    Unlock,
    LockAgain,
    Trust,
    /// Remove the context's pin from `settings.toml`: Stop Trusting, or Remove the Old Trust
    /// when the pin is for another server.
    Untrust {
        stale: bool,
    },
}

impl LockEntry {
    fn label(self) -> &'static str {
        match self {
            LockEntry::Unlock => "Unlock for This Session…",
            LockEntry::LockAgain => "Lock Again",
            LockEntry::Trust => "Trust This Cluster…",
            LockEntry::Untrust { stale: false } => "Stop Trusting",
            LockEntry::Untrust { stale: true } => "Remove the Old Trust",
        }
    }

    fn action(self, cluster: String) -> Box<dyn Action> {
        match self {
            LockEntry::Unlock => Box::new(UnlockCluster { cluster }),
            LockEntry::LockAgain => Box::new(LockCluster { cluster }),
            LockEntry::Trust => Box::new(TrustCluster { cluster }),
            LockEntry::Untrust { .. } => Box::new(UntrustCluster { cluster }),
        }
    }
}

/// What a cluster's lock menu offers. Removing the trust is offered whenever `settings.toml`
/// holds a pin for the context (`trust` is not `NotTrusted`), whether or not it grants access
/// now: a pin whose removal failed after Stop Trusting (the cluster is protected meanwhile),
/// or one for another server. Unlocking and trusting need a server to pin to.
fn lock_menu(
    has_server: bool,
    protection: Protection,
    trust: &TrustState,
    settings_ok: bool,
) -> Vec<LockEntry> {
    let protected = protection == Protection::Protected && has_server;
    let unlocked = protection == Protection::Unlocked;
    let mut entries = Vec::new();
    if protected {
        entries.push(LockEntry::Unlock);
    }
    if unlocked {
        entries.push(LockEntry::LockAgain);
    }
    if (protected || unlocked) && settings_ok {
        entries.push(LockEntry::Trust);
    }
    if !matches!(trust, TrustState::NotTrusted) && settings_ok {
        entries.push(LockEntry::Untrust {
            stale: matches!(trust, TrustState::ServerChanged { .. }),
        });
    }
    entries
}

/// The lock button of a cluster's row (UP-55): a closed lock while protected, an open one while
/// unlocked for this session, a shield while trusted, and nothing for a cluster on this machine
/// (unless an old trust is left to remove). Its menu ([`lock_menu`]) unlocks, locks again,
/// trusts or stops trusting. It is not a tab stop, so a stray Space or Enter cannot open it.
fn render_lock_button(
    name: &str,
    title: &str,
    has_server: bool,
    protection: Protection,
    trust: &TrustState,
    settings_ok: bool,
    writes_paused: bool,
) -> Option<AnyElement> {
    let entries = lock_menu(has_server, protection, trust, settings_ok);
    let label = if writes_paused {
        format!("Lock for {title}: writes paused")
    } else {
        lock_label(title, protection)
    };
    let button = Button::new(SharedString::from(format!("lock-{name}")))
        .accessibility_label(label)
        .xsmall()
        .tab_stop(false);
    let pinned = !matches!(trust, TrustState::NotTrusted);
    let (button, tip) = match protection {
        Protection::Local if entries.is_empty() => return None,
        Protection::Local => (
            button.ghost().icon(FlintIcon::LockOpen),
            "On this machine: unlocked. Click to remove an old trust.",
        ),
        Protection::Protected if entries.is_empty() => {
            return Some(
                button
                    .ghost()
                    .icon(FlintIcon::Lock)
                    .disabled(true)
                    .tooltip("Protected. This context has no API server, so it cannot be unlocked.")
                    .into_any_element(),
            );
        }
        Protection::Protected if !has_server => (
            button.ghost().icon(FlintIcon::Lock),
            "Protected. This context has no API server now. Click to remove its old trust.",
        ),
        Protection::Protected if pinned => (
            button.ghost().icon(FlintIcon::Lock),
            "Protected: read-only in Flint, though settings.toml still holds a trust for it. \
             Click to unlock it, trust it, or remove that trust.",
        ),
        Protection::Protected => (
            button.ghost().icon(FlintIcon::Lock),
            "Protected: read-only in Flint. Click to unlock or trust it.",
        ),
        Protection::Unlocked => (
            button.warning().icon(FlintIcon::LockOpen),
            "Unlocked until Flint quits. Click to lock it again (shells already open keep \
             running) or trust it.",
        ),
        Protection::Trusted => (
            button.ghost().icon(FlintIcon::ShieldCheck),
            "Trusted: unlocked across restarts. Click to stop trusting it (shells already open \
             keep running).",
        ),
    };
    // The menu stays, so the lock can still be changed, but nothing here says unlocked.
    let (button, tip) = if writes_paused {
        (
            button.ghost().icon(FlintIcon::Lock),
            "Writes paused until Flint can read your kubeconfig files. Click for the lock options.",
        )
    } else {
        (button, tip)
    };
    let cluster = name.to_owned();
    // To the right of the lock, beside the sidebar: above or below it, the tooltip would cover
    // the cluster names of this row and its neighbours that it describes.
    let menu = button
        .tooltip(tip)
        .tooltip_placement(gpui_kit::component::Placement::Right)
        .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
            entries.iter().fold(menu, |menu, entry| {
                menu.item(
                    PopupMenuItem::new(entry.label()).on_click(registry::on_click_or(
                        entry.action(cluster.clone()),
                        |_, _, _| {},
                    )),
                )
            })
        });
    Some(
        div()
            .flex_none()
            // not-an-action: keeps the click on the menu button from selecting the row.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(menu)
            .into_any_element(),
    )
}

/// A server as the UI shows it, by its origin ([`flint_core::redact::server_origin`]: no path),
/// or "no server". Pins are compared on the exact URL, never on this text.
pub(super) fn server_text(server: Option<&str>) -> String {
    server.map_or("no server".to_owned(), flint_core::redact::server_origin)
}

/// The main area's notice that the active context moved. Servers are sanitized and kept on one
/// line, so a kubeconfig value can neither show a credential nor pass for other text.
fn repointed_text(cluster: &str, moved: &ServerMove) -> String {
    let shown = |server: Option<&str>| display::single_line(&server_text(server));
    let (old, new) = (shown(moved.old.as_deref()), shown(moved.new.as_deref()));
    if old == new {
        return format!(
            "{cluster} now points at a different API server. Both show as {new}: \
             what changed is in a part of the URL Flint hides."
        );
    }
    format!("{cluster} now points at a different API server. Was {old}, now {new}.")
}

/// The host and port of a server URL as the UI shows it, for a row's compact second line.
fn shown_host(server: &str) -> String {
    let shown = flint_core::redact::server_url(server);
    let rest = shown.split_once("://").map_or(shown.as_str(), |(_, r)| r);
    rest.split('/').next().unwrap_or(rest).to_owned()
}

/// How a dialog names the server a pin was made for. Two different URLs can show as the same
/// text, and "trusted at X, which is a different server" would then read as a contradiction.
/// Only the old URL's origin is named: its path is not needed to tell the two apart.
fn previous_address(server: &str, previous: &str) -> String {
    use flint_core::redact::{server_origin, server_url};
    let origin = server_origin(previous);
    if server_url(previous) == server_url(server) {
        "another URL that shows the same here".to_owned()
    } else if origin == server_origin(server) {
        format!("another path on {origin}")
    } else {
        origin
    }
}

/// [`previous_address`] for a context that may have no server now, as a sidebar tooltip says it.
pub(super) fn changed_from(server: Option<&str>, previous: &str) -> String {
    server.map_or_else(
        || flint_core::redact::server_origin(previous),
        |server| previous_address(server, previous),
    )
}

/// Asks before unlocking a protected cluster until Flint quits, naming the context and its
/// server (UP-55).
fn confirm_unlock(
    window: &mut Window,
    cx: &mut App,
    model: Entity<ClustersModel>,
    shown: &str,
    context: String,
    server: String,
) {
    let dialog = unlock_dialog(shown, &context, &server);
    confirm::open(window, cx, dialog, move |_, cx| {
        model.update(cx, |m, cx| m.unlock(&context, &server, cx));
    });
}

/// The unlock confirmation, naming the context and the server it points at. `shown` is what the
/// title calls it ([`ClusterNames::with_real`]).
fn unlock_dialog(shown: &str, context: &str, server: &str) -> DialogText {
    let context = flint_core::display::single_line(context);
    let server = flint_core::redact::server_origin(server);
    DialogText {
        title: format!("Unlock {shown}?"),
        text: format!(
            "Context: {context}\nServer: {server}\n\n\
             Until Flint quits or you lock it again, changes and code execution (shell, edit) \
             stop asking. This holds only while the context points at this server. Locking \
             stops new shells; open shells keep running."
        ),
        ok: "Unlock".into(),
        cancel: "Cancel".into(),
        id: "unlock-description",
        // Unlocking takes the button: Enter cancels, as closing and quitting do.
        default_cancel: true,
    }
}

/// Asks before trusting a cluster, naming the context and its server (UP-55).
fn confirm_trust(
    window: &mut Window,
    cx: &mut App,
    model: Entity<ClustersModel>,
    shown: &str,
    context: String,
    server: String,
    previous: Option<String>,
) {
    let dialog = trust_dialog(shown, &context, &server, previous.as_deref());
    confirm::open(window, cx, dialog, move |_, cx| {
        model.update(cx, |m, _| m.trust_cluster(context.clone(), server.clone()));
    });
}

/// The trust confirmation, naming the context and the server it points at (and the server it
/// was trusted at before, when the context moved).
fn trust_dialog(shown: &str, context: &str, server: &str, previous: Option<&str>) -> DialogText {
    let context = flint_core::display::single_line(context);
    let previous = previous.map(|previous| previous_address(server, previous));
    let server = flint_core::redact::server_origin(server);
    let mut text = format!("Context: {context}\nServer: {server}\n\n");
    if let Some(previous) = previous {
        text.push_str(&format!(
            "This context was trusted at {previous}, which is a different server.\n\n"
        ));
    }
    text.push_str(
        "Trust survives a restart: changes and code execution (shell, edit) stop asking. It is \
         stored in settings.toml and pinned to this server. If the context moves, the cluster \
         is protected again.",
    );
    DialogText {
        title: format!("Trust {shown}?"),
        text,
        ok: "Trust".into(),
        cancel: "Cancel".into(),
        id: "trust-description",
        // Trusting takes the button: Enter cancels.
        default_cancel: true,
    }
}

/// The settings error card at the top of the sidebar. Only a sanitized summary of `error` is
/// shown, in the card and its tooltip: parse errors can quote the file, which may hold
/// credentials. What to do, and what holds until then, is never cut.
fn settings_error_card(
    problem: SettingsProblem,
    error: &str,
    still: Option<&str>,
    theme: &Theme,
) -> AnyElement {
    let (message, detail) = watch_gaps::settings_text(problem, error, still);
    let shown = match problem {
        SettingsProblem::Invalid => div()
            .line_clamp(2)
            .child(without_settings_path(&detail).to_owned()),
        SettingsProblem::RestartNeeded => div().child(detail.clone()),
    };
    let tip = detail.clone();
    div()
        .id("settings-error")
        .aria_label(message.clone())
        .aria_description(detail)
        .mx_1()
        .mb_2()
        .px_2()
        .py_1p5()
        .rounded_md()
        .border_1()
        .border_color(theme.danger)
        .bg(theme.danger.opacity(0.1))
        .text_xs()
        .text_color(theme.danger)
        .child(message)
        .child(shown.text_color(theme.muted_foreground))
        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
        .test_support()
        .into_any_element()
}

/// What the settings error card shows of a parse error: its cause, line and column, without
/// the path after them, which the card has no room for (its heading names the file, and its
/// tooltip keeps the whole text). Other errors are shown as they are.
pub(in crate::ui) fn without_settings_path(summary: &str) -> &str {
    // The path starts at the first " in " after the cause; an unknown field's name comes before
    // that, and may itself be "in".
    let after_cause = if let Some(rest) = summary.strip_prefix("unknown field ") {
        rest.find(' ').map(|end| &rest[end..])
    } else {
        summary.strip_prefix("invalid TOML")
    };
    let Some(after_cause) = after_cause else {
        return summary;
    };
    match after_cause.find(" in ") {
        Some(at) => &summary[..summary.len() - after_cause.len() + at],
        None => summary,
    }
}

/// The width of a resize handle's band (gpui's 1 px line and 4 px of padding). A pane keeps this
/// much of its edge free of content, so the band takes the pointer only over empty space.
const HANDLE_GUTTER: f32 = 5.;

/// Whether the top of the main area needs its own strip to drag the window by: only where nothing
/// else draws there. The Settings page (with its own title bar), a set's bar and a held edit
/// have content at the top, and a strip over them would swallow presses meant for it.
fn window_strip_shown(
    has_cluster: bool,
    settings_open: bool,
    set_running: bool,
    edit_alone: bool,
) -> bool {
    !(has_cluster || settings_open || set_running || edit_alone)
}

/// The drag handle on one edge of a resizable pane.
fn pane_handle(id: &'static str, pane: Pane, edge: HandleEdge) -> impl IntoElement {
    resize_handle::<PaneDrag, PaneDrag>(id, Axis::Horizontal)
        .inside(edge)
        .on_drag(PaneDrag(pane), |drag, _, _, cx| {
            cx.stop_propagation();
            cx.new(|_| *drag)
        })
}

/// What to show when no contexts were found: the files searched and the `KUBECONFIG` value.
fn empty_state(
    model: &ClustersModel,
    copied: Option<&std::path::Path>,
    theme: &Theme,
) -> AnyElement {
    let kubeconfig_env = match &model.kubeconfig_env {
        Some(v) if !v.is_empty() => v.to_string_lossy().into_owned(),
        Some(_) => "(set but empty)".to_owned(),
        None => "(not set)".to_owned(),
    };
    v_flex()
        .key_context(registry::SIDEBAR_BUTTON)
        .px_2()
        .gap_1()
        .text_sm()
        .text_color(theme.muted_foreground)
        .child(
            div()
                .id("kubeconfig-empty")
                .aria_label("No contexts found in your kubeconfig files.")
                .child("No contexts found in your kubeconfig files.")
                .test_support(),
        )
        .child({
            let line = format!("KUBECONFIG: {kubeconfig_env}");
            let tip = line.clone();
            div()
                .id("kubeconfig-env")
                .aria_label(line.clone())
                .text_xs()
                .pt_1()
                .min_w_0()
                .child(line)
                .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                .test_support()
        })
        .child(div().text_xs().child("Searched:"))
        .children(
            model
                .kubeconfig_paths
                .iter()
                .enumerate()
                .map(|(i, (path, exists))| {
                    searched_path_row(i, path, *exists, copied == Some(path.as_path()), theme)
                }),
        )
        .when(model.kubeconfig_paths.is_empty(), |el| {
            el.child(div().text_xs().pl_2().child("(no paths: HOME is not set)"))
        })
        .child(open_paths_settings_button())
        .into_any_element()
}

const DUPLICATE_HEIGHT: f32 = 24.;

fn duplicate_warning(
    i: usize,
    entry: &flint_core::kubeconfig::ShadowedEntry,
    warning: Hsla,
) -> AnyElement {
    let server = entry
        .origin
        .as_ref()
        .map(|s| format!(" ({s})"))
        .unwrap_or_default();
    let text = display::single_line(&format!(
        "{} “{}” — using {}{server}",
        entry.kind,
        entry.name,
        display::file_name(&entry.winner)
    ));
    let detail = format!(
        "{text}\nUsing {}\nIgnoring {}\nRename the duplicate and update references to it in the ignored file.",
        display::single_line(&entry.winner.display().to_string()),
        display::single_line(&entry.ignored.display().to_string())
    );
    div()
        .id(("kubeconfig-duplicate", i))
        .aria_label(text.clone())
        .aria_description(detail.clone())
        .h(super::text_size::at_base(DUPLICATE_HEIGHT))
        .px_2()
        .text_xs()
        .text_color(warning)
        .truncate()
        .child(text)
        .tooltip(move |window, cx| Tooltip::new(detail.clone()).build(window, cx))
        .test_support()
        .into_any_element()
}

/// Opens Settings on the kubeconfig paths section.
fn open_paths_settings_button() -> Button {
    Button::new("kubeconfig-open-settings")
        .xsmall()
        .ghost()
        .label("Open Settings")
        .tooltip("Add or change the kubeconfig files Flint reads")
        .on_click(registry::on_click(ShowSettingsSection {
            section: super::settings_view::Section::Paths,
        }))
}

/// One searched kubeconfig file: its whole path, broken at `/` and wrapped rather than cut, a
/// note when the file is not there, and a button that copies the path (saying "Copied" after).
/// The button is keyed by the path, so a press held across a reload still copies the path it
/// was pressed on.
fn searched_path_row(
    i: usize,
    path: &std::path::Path,
    exists: bool,
    copied: bool,
    theme: &Theme,
) -> AnyElement {
    let text = searched_path_text(path, exists);
    // A path that is not UTF-8 cannot be put on the clipboard as it is: no other path is copied
    // in its place.
    let copyable = path.to_str().map(str::to_owned);
    let button = Button::new(copy_path_button_id(path))
        .xsmall()
        .ghost()
        .label(if copied { "Copied" } else { "Copy Path" });
    v_flex()
        .pl_2()
        .gap_0p5()
        .child(
            div()
                .id(("searched-path", i))
                .aria_label(text.clone())
                .text_xs()
                .min_w_0()
                .when(!exists, |el| el.text_color(theme.danger))
                .child(text)
                .test_support(),
        )
        .child(match copyable {
            Some(path) => button
                .on_click(registry::on_click(CopyKubeconfigPath { path }))
                .into_any_element(),
            None => v_flex()
                .child(button.disabled(true))
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("This path is not valid UTF-8, so it cannot be copied."),
                )
                .into_any_element(),
        })
        .into_any_element()
}

/// The id of a searched file's Copy Path button. Two paths that are not UTF-8 can read the same
/// when displayed, so theirs is built from the escaped bytes.
fn copy_path_button_id(path: &std::path::Path) -> SharedString {
    match path.to_str() {
        Some(path) => format!("copy-searched-path-{path}"),
        None => format!("copy-searched-bytes-{:?}", path.as_os_str()),
    }
    .into()
}

/// How the sidebar names a searched file: the path, and "(not found)" when it does not exist.
fn searched_path_text(path: &std::path::Path, exists: bool) -> String {
    format!(
        "{}{}",
        path.display(),
        if exists { "" } else { " (not found)" }
    )
}

/// What the main area says when no kubeconfig file had a context.
#[derive(Debug, Clone, PartialEq, Eq)]
struct NoContextsText {
    title: &'static str,
    lines: Vec<String>,
}

/// Where Flint looked for contexts and what to do about it, given `KUBECONFIG` as Flint saw it.
/// Paths are named the way the user sets them (`~`, `KUBECONFIG`, `kubeconfig_paths`), never
/// as full local paths: the sidebar lists the files themselves. When a file could not be
/// read (`unreadable`), that is the likely cause, so it is said first.
fn no_contexts_text(kubeconfig_env: Option<&std::ffi::OsStr>, unreadable: bool) -> NoContextsText {
    let searched = match kubeconfig_env {
        Some(v) if !v.is_empty() => "the files KUBECONFIG names".to_owned(),
        // An empty KUBECONFIG falls back to the default file, as with kubectl.
        Some(_) => "~/.kube/config (KUBECONFIG is empty)".to_owned(),
        None => "~/.kube/config (KUBECONFIG is not set)".to_owned(),
    };
    let mut lines = Vec::new();
    if unreadable {
        lines.push(
            "A kubeconfig file could not be read: the sidebar names it and the error. Fix the \
             file, and Flint reloads it."
                .to_owned(),
        );
    }
    lines.extend([
        format!(
            "Flint looked in {searched}, and in any kubeconfig_paths in settings.toml. No contexts could be loaded."
        ),
        "Create a context (for example with kind create cluster or aws eks \
             update-kubeconfig), or add files in Settings → Paths and click Save. Flint reloads \
             these files when they change; a new KUBECONFIG value takes effect when Flint \
             restarts."
            .to_owned(),
        "The sidebar lists every file searched.".to_owned(),
    ]);
    NoContextsText {
        title: "No clusters found",
        lines,
    }
}

/// The header's breadcrumb: `crumbs` as text and tooltip, separated by dots, the last one in the
/// foreground colour. A detail's object name is a resource name, so monospace like the list's
/// names.
fn header_breadcrumb(crumbs: Vec<(SharedString, String)>, mono_last: bool, theme: &Theme) -> Div {
    let crumb_count = crumbs.len();
    // Clipped: a cluster filling the row leaves no room for the chevrons after it.
    let mut breadcrumb = h_flex()
        .flex_1()
        .min_w_0()
        .overflow_hidden()
        .gap_1()
        .text_sm();
    for (i, (text, tip)) in crumbs.into_iter().enumerate() {
        if i > 0 {
            breadcrumb = breadcrumb.child(
                div()
                    .flex_none()
                    .text_color(theme.muted_foreground)
                    .child("·"),
            );
        }
        let last = i + 1 == crumb_count;
        breadcrumb = breadcrumb.child(
            div()
                .id(("crumb", i))
                .aria_label(text.clone())
                .test_support()
                .min_w_0()
                .truncate()
                // The other crumbs give way first: the first is cut only when it alone is wider
                // than the breadcrumb.
                .when(i == 0, |el| el.flex_none().max_w_full())
                .when(!last, |el| el.text_color(theme.muted_foreground))
                .when(last && mono_last, |el| {
                    el.font_family(theme.mono_font_family.clone())
                })
                .child(text)
                .when(!tip.is_empty(), |el| {
                    el.tooltip(move |window, cx| {
                        cap_width(Tooltip::new(tip.clone())).build(window, cx)
                    })
                    .tooltip_show_delay(SHOW_DELAY)
                }),
        );
    }
    breadcrumb
}

/// The main header around `breadcrumb`: `status` chips and `actions` after it on the same row,
/// or on a second row when the area is narrow. Status chips and actions form separate groups
/// with a vertical separator between them.
fn header_shell(
    breadcrumb: Div,
    detail_alone: bool,
    two_rows: bool,
    status: Vec<AnyElement>,
    actions: Vec<AnyElement>,
    theme: &Theme,
) -> AnyElement {
    let has_both = !status.is_empty() && !actions.is_empty();
    let controls = h_flex()
        .flex_none()
        .items_center()
        .gap_2()
        .when(!status.is_empty(), |el| {
            el.child(
                h_flex()
                    .id("header-status-group")
                    .flex_none()
                    .items_center()
                    .gap_1p5()
                    .children(status)
                    .test_support(),
            )
        })
        .when(has_both, |el| {
            el.child(
                div()
                    .id("header-controls-separator")
                    .flex_none()
                    .w(px(1.))
                    .h(px(14.))
                    .bg(theme.border)
                    .test_support(),
            )
        })
        .when(!actions.is_empty(), |el| {
            el.child(
                h_flex()
                    .id("header-actions-group")
                    .flex_none()
                    .items_center()
                    .gap_1()
                    .children(actions)
                    .test_support(),
            )
        });
    let first_row = super::theme::moves_window(h_flex())
        .h(px(HEADER_HEIGHT))
        .flex_none()
        .px_3()
        .gap_2()
        .when(detail_alone, |el| {
            el.child(
                div().flex_none().child(
                    Button::new("detail-back")
                        .xsmall()
                        .ghost()
                        .icon(IconName::ChevronLeft)
                        .label("Back")
                        .tooltip_with_action(
                            registry::label::<BackToList>(),
                            &BackToList,
                            Some(registry::WORKSPACE),
                        )
                        .on_click(registry::on_click(BackToList)),
                ),
            )
        })
        .child(breadcrumb);
    if two_rows {
        v_flex()
            .id("main-header")
            .w_full()
            .flex_none()
            .border_b_1()
            .border_color(theme.border)
            .child(first_row.w_full())
            .child(
                h_flex()
                    .id("header-controls-row")
                    .w_full()
                    .h(px(HEADER_HEIGHT))
                    .flex_none()
                    .px_3()
                    .gap_2()
                    .justify_end()
                    .child(controls)
                    .test_support(),
            )
            .test_support()
            .into_any_element()
    } else {
        first_row
            .border_b_1()
            .border_color(theme.border)
            .child(super::theme::keeps_press(controls))
            .into_any_element()
    }
}

/// Whether a main area this wide puts the detail-alone header's controls on a second row.
fn header_needs_two_rows(main_width: f32) -> bool {
    main_width < HEADER_ONE_ROW_MIN_WIDTH
}

/// Which header controls work in the view shown. The header always draws every control, so
/// the pointer target of each stays put between views; a control that does not apply is
/// disabled, not dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HeaderControls {
    namespaces: bool,
    keep_watching: bool,
    watch_mode: bool,
}

/// A cluster's header: none works while its connection failed (no namespaces to pick, nothing
/// to watch; the main area offers Retry), and the namespace filter only for a namespaced kind,
/// never on the Overview, which covers every namespace.
fn header_controls(
    coverage: &Coverage,
    list: Option<&super::list::ResourceList>,
    every_namespace: bool,
    overview: bool,
) -> HeaderControls {
    let stopped = connection_stopped(coverage);
    HeaderControls {
        namespaces: !stopped
            && !every_namespace
            && !overview
            && list.is_none_or(|l| l.namespaced()),
        keep_watching: !stopped,
        watch_mode: !stopped,
    }
}

/// A set's header: the namespace filter is the set's own, while its list of a namespaced kind
/// is shown. The watch controls are each a cluster's own setting, so none applies to the set.
fn set_header_controls(namespaces: bool) -> HeaderControls {
    HeaderControls {
        namespaces,
        keep_watching: false,
        watch_mode: false,
    }
}

fn centered(content: impl IntoElement) -> AnyElement {
    v_flex()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .items_center()
        .justify_center()
        .p_6()
        .overflow_hidden()
        .child(content)
        .into_any_element()
}

fn mode_name(mode: WatchMode) -> &'static str {
    match mode {
        WatchMode::All => "all kinds",
        WatchMode::OnView => "on view",
    }
}

/// The watch mode button's label: "Live: all kinds" or "Live: on view".
fn watch_mode_label(mode: WatchMode) -> &'static str {
    match mode {
        WatchMode::All => "Live: all kinds",
        WatchMode::OnView => "Live: on view",
    }
}

/// The watch mode button's label on a narrow header's second row.
fn watch_mode_short_label(mode: WatchMode) -> &'static str {
    match mode {
        WatchMode::All => "Live: all",
        WatchMode::OnView => "Live: on view",
    }
}

/// `text` cut to `max` characters, with an ellipsis in place of the cut part.
fn ellipsize(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let head: String = text.chars().take(max.saturating_sub(1)).collect();
    format!("{head}…")
}

/// "All namespaces", "demo", or "3 namespaces".
pub fn namespace_summary(filter: &[String]) -> String {
    match filter {
        [] => "All namespaces".to_owned(),
        [one] => one.clone(),
        many => format!("{} namespaces", many.len()),
    }
}

/// The External Secrets screens as the header names them.
const EXTERNAL_SECRETS: &str = "External Secrets";

/// Why the namespace filter is off on the Overview.
const OVERVIEW_NAMESPACES: &str =
    "Overview covers all namespaces. A saved filter still applies to lists.";

/// Why the namespace filter is off on an External Secrets screen.
const EVERY_NAMESPACE: &str = "External Secrets always shows every namespace.";

/// The prefix that names a single namespace chip.
const NAMESPACE_PREFIX: &str = "Namespace: ";

/// [`namespace_button_text`] as drawn. A single namespace gets a `"Namespace: "` prefix so the
/// chip names what it shows, but only when the prefix and the whole name fit in
/// [`NAMESPACE_LABEL_MAX_CHARS`]: a longer name is drawn alone, cut to that width, so the chip
/// never grows past what the header has room for. The limited text must stay whole.
fn namespace_label(filter: &[String], summary: &str) -> String {
    match filter {
        [one] if one == summary => {
            let prefixed = NAMESPACE_PREFIX.chars().count() + summary.chars().count();
            if prefixed <= NAMESPACE_LABEL_MAX_CHARS {
                format!("{NAMESPACE_PREFIX}{summary}")
            } else {
                ellipsize(summary, NAMESPACE_LABEL_MAX_CHARS)
            }
        }
        _ => summary.to_owned(),
    }
}

/// The namespace button's text: [`namespace_summary`], or, on a list that fell back to the
/// namespaces the account can read and does not cover the whole selection, what it really covers.
fn namespace_button_text(filter: &[String], limit: Option<&flint_core::NamespaceLimit>) -> String {
    let Some(limit) = limit else {
        return namespace_summary(filter);
    };
    if filter.is_empty() {
        return match limit.listed.len() {
            0 => "No namespaces (limited)".to_owned(),
            1 => "1 namespace (limited)".to_owned(),
            n => format!("{n} namespaces (limited)"),
        };
    }
    let covered = filter.iter().filter(|n| limit.listed.contains(n)).count();
    match filter.len() {
        selected if covered == selected => namespace_summary(filter),
        1 => "0 of 1 namespace (limited)".to_owned(),
        selected => format!("{covered} of {selected} namespaces (limited)"),
    }
}

impl Workspace {
    /// Builds the menu bar again once this render is over, when the active cluster, the clusters
    /// listed or what an action can do changed (the guards read the workspace, which is being
    /// updated now). A draw that finds the cluster, the panes and the names as the menu bar's inputs
    /// stand for now collects nothing: only the enabled states are asked.
    fn sync_menus(&self, names: &ClusterNames, cx: &mut Context<Self>) {
        let panes = super::app_menus::PaneMenu {
            clusters_collapsed: self.panes.clusters_collapsed,
            navigation_collapsed: self.panes.navigation_collapsed,
            dock_visible: self.dock.read(cx).is_visible(),
            dock_maximized: self.dock_maximized,
        };
        let model = self.model.read(cx);
        let cluster = model.active_cluster().map(|c| c.info.name.as_str());
        let stops_watching = cluster
            .and_then(|cluster| model.keep_watching(cluster))
            .is_some_and(|view| !keep_watching::saves_on(view));
        if super::app_menus::inputs_match(cx, cluster, stops_watching, panes, names) {
            cx.defer(super::app_menus::refresh);
            return;
        }
        let cluster = cluster.map(str::to_owned);
        let clusters: Vec<(String, String)> = model
            .clusters
            .iter()
            .map(|c| (c.info.name.clone(), names.with_real(&c.info.name)))
            .collect();
        let given =
            super::app_menus::Given::new(cluster.clone(), stops_watching, panes, names.clone());
        cx.defer(move |cx| {
            super::app_menus::update_for(cx, given, |inputs| {
                inputs.cluster = cluster;
                inputs.stops_watching = stops_watching;
                inputs.clusters = clusters;
                inputs.panes = panes;
            })
        });
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_namespace_picker_with_dialog(window, cx);
        self.close_finished_held_edit(window, cx);
        self.settings_follow_dialog(window, cx);
        self.home_follow_main(window, cx);
        // The open menu of a problem row, over everything but the palette.
        self.follow_problem_rows(cx);
        let problem_menu = row_menu::drawn_row_menu(&*self, window, cx);
        self.recordings_follow_main(cx);
        self.action_log_follow_main(cx);
        self.follow_set_focus(window);
        self.external_secrets_follow_main(cx);
        self.follow_threshold_rows(cx);
        self.leave_disabled_sign_in_switch(window, cx);
        self.close_orphaned_threshold_entry(window, cx);
        self.sync_settings_fields(window, cx);
        self.sync_network_fields(window, cx);
        let window_width = f32::from(window.viewport_size().width);
        let window_height = f32::from(window.viewport_size().height);
        self.sync_narrow_layout(window_width, window, cx);
        self.sync_usage_visibility(cx);
        self.follow_set_list(cx);
        self.follow_screen(cx);
        self.follow_dock_clusters(cx);
        let maximized = self.dock_maximized;
        self.dock
            .update(cx, |dock, cx| dock.set_maximized(maximized, cx));
        self.two_row_header = self.header_has_two_rows(window_width, cx);
        let names = self.cluster_names(cx);
        self.sync_menus(&names, cx);
        if let Some(view) = &self.recordings {
            view.update(cx, |view, cx| view.set_names(names.clone(), cx));
        }
        if let Some(view) = &self.action_log {
            view.update(cx, |view, cx| view.set_names(names, cx));
        }
        let cx: &Context<Self> = cx;
        let theme = cx.theme();
        // With Home shown there is no header either.
        let home_shown = self.home_shown(cx);
        let has_cluster = self.model.read(cx).active_cluster().is_some() && !home_shown;
        // Home is drawn first in the main area, so a running set or a held edit under it draws
        // nothing there: the strip is chosen from the view actually shown.
        let strip_shown = window_strip_shown(
            has_cluster,
            self.settings_page.open,
            self.sets.running.is_some() && !home_shown,
            self.edit_shown_alone(cx).is_some() && !home_shown,
        );
        let widths = self.layout(window_width, cx);
        let traffic_lights = super::theme::traffic_light_inset(window);
        let nav_inset = px((f32::from(traffic_lights) - widths.clusters).max(0.));
        let main_under_traffic_lights = nav_inset > px(widths.navigation);
        h_flex()
            .id("workspace")
            .key_context(super::keymap::workspace_context(
                self.model.read(cx).settings.keymap,
                self.keys_reach(cx),
            ))
            .map(|el| self.register_actions(el, cx))
            .map(|el| self.register_set_actions(el, cx))
            .map(|el| self.register_settings_actions(el, cx))
            .map(|el| self.register_recordings_actions(el, cx))
            .map(|el| self.register_action_log_actions(el, cx))
            // Captured, as the list reports no change for the row already selected: asking for
            // a row or object shows the detail, and asking for the filter shows the list. A
            // right-click selects its row without leaving it: the row hosts the context menu.
            .capture_any_mouse_down(cx.listener(|this, event: &MouseDownEvent, _, _| {
                this.right_press = event.button == MouseButton::Right;
            }))
            .capture_action(cx.listener(|this, _: &SelectRow, _, _| {
                let right_click = std::mem::take(&mut this.right_press);
                this.list_in_front = right_click;
                this.menu_row_pending = right_click;
                // Only a detail the right-click opens stays out of the layout: one already beside
                // the list keeps its room.
                this.right_selected = right_click && this.detail.is_none();
            }))
            // A set's row: only a press for its menu (`CombinedListEvent::MenuPressed`, which
            // comes after this) keeps the list in front, and a detail opened by a right-click
            // stays out of the layout while the menu is open.
            .capture_action(cx.listener(|this, _: &SelectCombinedRow, _, _| {
                let right_click = std::mem::take(&mut this.right_press);
                this.menu_row_pending = false;
                this.right_selected = right_click && this.detail.is_none();
            }))
            // A menu the keys open is no right-click's: the detail it showed keeps its room.
            .capture_action(cx.listener(|this, _: &ShowRowMenu, _, _| {
                this.right_selected = false;
            }))
            .capture_action(cx.listener(|this, _: &OpenObject, _, _| {
                this.list_in_front = false;
                this.leave_home();
            }))
            // What shows in the detail brings it in front of the list in a narrow window.
            .capture_action(cx.listener(|this, _: &EditYaml, _, cx| this.show_detail_in_front(cx)))
            .capture_action(
                cx.listener(|this, _: &ShowOverview, _, cx| this.show_detail_in_front(cx)),
            )
            .capture_action(cx.listener(|this, _: &ShowYaml, _, cx| this.show_detail_in_front(cx)))
            .capture_action(
                cx.listener(|this, _: &GoToYamlProblem, _, cx| this.show_detail_in_front(cx)),
            )
            .capture_action(
                cx.listener(|this, _: &NextYamlProblem, _, cx| this.show_detail_in_front(cx)),
            )
            .capture_action(
                cx.listener(|this, _: &PreviousYamlProblem, _, cx| this.show_detail_in_front(cx)),
            )
            // A changed draft's Cancel asks (#1328): the edit comes to the front first, so the
            // question opens over it and Keep editing returns there.
            .capture_action(cx.listener(|this, _: &CancelYamlEdit, window, cx| {
                if this
                    .unapplied_edit(cx)
                    .is_some_and(|detail| detail.read(cx).can_cancel_edit())
                {
                    this.close_settings(window, cx);
                    if this.settings_page.open {
                        // Its own unsaved edits are asked about first: the YAML edit stays.
                        cx.stop_propagation();
                        return;
                    }
                    this.list_in_front = false;
                    this.leave_home();
                }
            }))
            .capture_action(cx.listener(|this, _: &FocusFilter, _, _| this.list_in_front = true))
            .child(
                // The fallback focus target: zero-sized, so no click lands on it.
                div()
                    .id("workspace-focus")
                    .absolute()
                    .size_0()
                    .track_focus(&self.focus),
            )
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .on_drag_move(cx.listener(|this, e: &DragMoveEvent<PaneDrag>, _, cx| {
                let pane = e.drag(cx).0;
                let x = f32::from(e.event.position.x - e.bounds.origin.x);
                let width = f32::from(e.bounds.size.width);
                this.drag_pane(pane, x, width, cx);
            }))
            .on_drag_move(cx.listener(|this, e: &DragMoveEvent<DockDrag>, _, cx| {
                let bottom = e.bounds.origin.y + e.bounds.size.height;
                let height = f32::from(bottom - e.event.position.y);
                this.resize_dock(height, f32::from(e.bounds.size.height), cx);
            }))
            .child(
                self.render_sidebar(
                    &widths,
                    traffic_lights,
                    theme,
                    self.sidebar_focus.is_focused(window)
                        || self
                            .cluster_filter
                            .read(cx)
                            .focus_handle(cx)
                            .is_focused(window),
                    cx,
                ),
            )
            .when(widths.navigation > 0., |el| {
                el.child(self.render_nav_column(widths.navigation, nav_inset, theme, cx))
            })
            .child(
                // The main area over the dock, which spans it whichever cluster is active.
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .relative()
                    // Reserve the title row where the side panes leave window controls over
                    // the main area. Views without a header also need a strip to drag by.
                    .when(
                        main_under_traffic_lights || (strip_shown && !self.dock_maximized),
                        |el| {
                            el.child(
                                super::theme::moves_window(div())
                                    .absolute()
                                    .top_0()
                                    .left_0()
                                    .w_full()
                                    .h(px(HEADER_HEIGHT)),
                            )
                        },
                    )
                    .when(!self.dock_maximized, |el| {
                        el.child(
                            v_flex()
                                .flex_1()
                                .min_h_0()
                                .w_full()
                                .when(main_under_traffic_lights, |el| el.pt(px(HEADER_HEIGHT)))
                                .children(self.kubeconfig_notices(theme, cx))
                                .child(
                                    h_flex().flex_1().min_h_0().w_full().child(self.render_main(
                                        window_width,
                                        theme,
                                        cx,
                                    )),
                                ),
                        )
                    })
                    // Over the dock too, so a refusal or a drain is seen with the dock maximized.
                    .children(resource_actions::drain_strips(
                        || self.cluster_names(cx),
                        window.window_handle().window_id(),
                        &self.write_stack_focus,
                        theme,
                        cx,
                    ))
                    .children(super::fleet_view::run_strip(self, theme, cx))
                    .children(self.render_forward_failures(theme, cx))
                    .when_some(self.action_error.clone(), |el, why| {
                        el.child(refusal_strip(why, theme))
                    })
                    .when_some(self.copied_name.clone(), |el, name| {
                        el.child(copied_strip(&name, theme))
                    })
                    .when_some(self.note.clone(), |el, note| {
                        el.child(said_strip(note, theme))
                    })
                    .when_some(self.recording_note().map(str::to_owned), |el, note| {
                        el.child(recording_strip(note, theme))
                    })
                    .when(self.dock.read(cx).is_visible(), |el| {
                        el.child(self.render_dock(window_height, main_under_traffic_lights, theme))
                    }),
            )
            .children(problem_menu)
            .when_some(self.palette.as_ref(), |el, (palette, _)| {
                // Over everything, near the top, as in Zed. The overlay itself takes no clicks.
                el.child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full()
                        .flex()
                        .justify_center()
                        // As tall as its content: a click below it is outside it.
                        .items_start()
                        .pt(px(56.))
                        .px_4()
                        .child(palette.clone()),
                )
            })
    }
}

/// What a row's Copy Name copied, as its strip and the window's state say it.
pub(in crate::ui) fn copied_text(name: &str) -> String {
    format!("Copied {name}")
}

/// What a row's Copy Name copied: a strip like [`refusal_strip`], with a check mark.
fn copied_strip(name: &str, theme: &Theme) -> impl IntoElement {
    status_strip(
        "copied-name",
        IconName::Check,
        theme.info,
        copied_text(name),
        theme,
    )
    .test_support()
}

/// What a row's Copy Name copied: a strip like [`refusal_strip`], with a check mark.
fn said_strip(text: String, theme: &Theme) -> impl IntoElement {
    status_strip(
        "said-note",
        IconName::Check,
        theme.info,
        text.clone(),
        theme,
    )
    .test_support()
}

/// That a recording started: a strip like [`copied_strip`].
fn recording_strip(note: String, theme: &Theme) -> impl IntoElement {
    status_strip("recording-note", IconName::Check, theme.info, note, theme).test_support()
}

/// Why a Logs or Shell did not open: a row of its own between the main area and the dock, so
/// it covers neither the list nor the pane (they give up its height while it shows), one line
/// high whatever it says (the full sentence is in its tooltip), with a warning icon.
fn refusal_strip(why: String, theme: &Theme) -> impl IntoElement {
    let full: SharedString = why.clone().into();
    status_strip(
        "action-error",
        IconName::TriangleAlert,
        theme.warning,
        why,
        theme,
    )
    .tooltip(move |window, cx| Tooltip::new(full.clone()).build(window, cx))
    .test_support()
}

/// A one-line strip between the main area and the dock: an icon in `color`, then `text`.
fn status_strip(
    id: &'static str,
    icon: IconName,
    color: Hsla,
    text: String,
    theme: &Theme,
) -> Stateful<Div> {
    h_flex()
        .id(id)
        .flex_none()
        .w_full()
        .gap_2()
        .px_3()
        .py_1()
        .text_xs()
        .bg(color.opacity(0.1))
        .border_t_1()
        .border_color(theme.border)
        .child(Icon::new(icon).xsmall().flex_none().text_color(color))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_color(theme.foreground)
                .child(text),
        )
}

/// How long the reason a Logs or Shell did not open stays shown.
pub(in crate::ui) const ACTION_ERROR_SHOWN: std::time::Duration =
    std::time::Duration::from_secs(10);

/// Whether a tab opened for a detail action takes focus (see [`TakeFocus`]).
fn takes_focus(focus: &TakeFocus, window: &Window, cx: &App) -> bool {
    match focus {
        TakeFocus::Yes => true,
        TakeFocus::IfStill(then) => window.focused(cx) == *then,
    }
}

#[path = "workspace_actions.rs"]
mod actions;

#[path = "workspace_disconnect.rs"]
mod disconnect;
#[path = "workspace_dock_clusters.rs"]
mod dock_clusters;
#[path = "workspace_on_screen.rs"]
mod on_screen;

#[path = "workspace_external_secrets.rs"]
mod external_secrets_entry;

#[path = "recordings_workspace.rs"]
mod recordings_entry;

#[path = "action_log_workspace.rs"]
mod action_log_entry;

#[path = "workspace_es_refresh.rs"]
mod es_refresh;

#[path = "workspace_forward_notices.rs"]
mod forward_notices;

#[path = "workspace_forwards.rs"]
pub(in crate::ui) mod forwards;

#[path = "workspace_home.rs"]
mod home_entry;

#[cfg(test)]
#[path = "workspace_home_tests.rs"]
mod home_tests;

#[path = "workspace_keys.rs"]
mod keys;

#[path = "workspace_watch_gaps.rs"]
mod watch_gaps;
#[cfg(test)]
pub(in crate::ui) use watch_gaps::Revealed;

#[path = "workspace_problem_menu.rs"]
mod problem_menu;

#[path = "workspace_problems.rs"]
pub(in crate::ui) mod problems;

#[path = "workspace_settings.rs"]
pub(in crate::ui) mod settings_entry;

#[path = "workspace_settings_logs_paths.rs"]
mod settings_logs_paths;

#[path = "workspace_settings_network.rs"]
mod settings_network;

#[path = "workspace_settings_webhook.rs"]
mod settings_webhook;

#[path = "workspace_row_actions.rs"]
mod row_actions;

#[path = "workspace_recording.rs"]
pub(in crate::ui) mod recording;

#[path = "workspace_sets.rs"]
mod sets;

#[path = "workspace_set_logs.rs"]
mod set_logs;
pub(in crate::ui) use sets::OpenSet;

#[path = "workspace_thresholds.rs"]
mod thresholds_entry;

#[cfg(test)]
#[path = "keyboard_tests.rs"]
mod keyboard_tests;

#[cfg(test)]
#[path = "leak_tests.rs"]
mod leak_tests;

#[cfg(test)]
#[path = "narrow_layout_tests.rs"]
mod narrow_layout_tests;

#[cfg(any(test, feature = "automation"))]
#[path = "workspace_state.rs"]
mod state;

#[path = "workspace_unapplied.rs"]
pub(in crate::ui) mod unapplied;

/// A sidebar row's keep-watching toggle, once the core has reported it.
type KeepRowState = Option<KeepWatchView>;

#[cfg(test)]
#[path = "workspace_unapplied_tests.rs"]
mod unapplied_tests;

#[cfg(test)]
#[path = "workspace_view_tests.rs"]
mod view_tests;

#[cfg(test)]
mod tests {
    use super::{
        HANDLE_GUTTER, Layout, LockEntry, MIN_LIST_WIDTH, NAMESPACE_LABEL_MAX_CHARS, ServerMove,
        access_mode_short_text, control_name, copy_path_button_id, layout, lock_label, lock_menu,
        mode_name, namespace_label, namespace_summary, no_contexts_text, repointed_text,
        watch_mode_label, window_strip_shown, without_settings_path,
    };
    use flint_core::settings::{PaneWidths, TrustState};
    use flint_core::{Protection, WatchMode};

    #[cfg(unix)]
    #[test]
    fn paths_that_display_alike_have_their_own_copy_buttons() {
        use std::os::unix::ffi::OsStrExt as _;
        let path = |bytes| std::path::Path::new(std::ffi::OsStr::from_bytes(bytes));
        let (first, second) = (path(b"/tmp/\xff"), path(b"/tmp/\xfe"));
        assert_eq!(first.display().to_string(), second.display().to_string());
        assert_ne!(copy_path_button_id(first), copy_path_button_id(second));
    }

    // covers UP-12: the card keeps the cause, line and column and leaves the path out.
    #[test]
    fn the_settings_error_card_leaves_out_the_path_of_a_parse_error() {
        for (full, shown) in [
            (
                "invalid TOML at line 2, column 15 in /tmp/a in b/settings.toml",
                "invalid TOML at line 2, column 15",
            ),
            (
                "unknown field namespace at line 1, column 1 in /tmp/settings.toml",
                "unknown field namespace at line 1, column 1",
            ),
            (
                "unknown field in at line 2, column 1 in /tmp/settings.toml",
                "unknown field in at line 2, column 1",
            ),
            ("unknown field in in /tmp/settings.toml", "unknown field in"),
            ("invalid TOML in /tmp/settings.toml", "invalid TOML"),
            (
                "could not read /tmp/settings.toml: stored in a bad place",
                "could not read /tmp/settings.toml: stored in a bad place",
            ),
        ] {
            assert_eq!(without_settings_path(full), shown);
        }
    }

    #[test]
    fn the_short_access_modes_stay_distinct() {
        let short = [
            Protection::Protected,
            Protection::Local,
            Protection::Unlocked,
            Protection::Trusted,
        ]
        .map(access_mode_short_text);
        assert_eq!(short, ["Read-only", "Local", "Unlocked", "Trusted"]);
    }

    #[test]
    fn a_move_between_servers_that_show_alike_says_so() {
        let moved = ServerMove {
            old: Some("https://proxy.example.com/k8s/@old".to_owned()),
            new: Some("https://proxy.example.com/k8s/@new".to_owned()),
        };
        let text = repointed_text("dev", &moved);
        assert!(text.contains("Flint hides"), "{text}");
        assert!(!text.contains("Was "), "{text}");
        assert!(!text.contains("@old") && !text.contains("@new"), "{text}");
    }

    #[test]
    fn notices_and_dialogs_show_only_the_server_origin() {
        let old = "https://proxy.example.com:6443/k8s/clusters/c-old?x=1";
        let new = "https://other.example.com/k8s/clusters/c-new";
        let moved = ServerMove {
            old: Some(old.to_owned()),
            new: Some(new.to_owned()),
        };
        let mut texts = vec![
            repointed_text("dev", &moved),
            super::server_text(Some(old)),
            super::unlock_dialog("dev", "dev", old).text,
            super::trust_dialog("dev", "dev", old, Some(new)).text,
        ];
        assert!(
            texts[0].contains("Was https://proxy.example.com:6443, now https://other.example.com.")
        );
        for text in texts.drain(..) {
            assert!(!text.contains("/k8s") && !text.contains("x=1"), "{text}");
            assert!(text.contains("https://proxy.example.com:6443"), "{text}");
        }
    }

    // A title that is the context stays short; any other carries the context, and a context
    // written to look like another cluster's control name still gets a name of its own.
    #[test]
    fn control_names_tell_clusters_apart() {
        assert_eq!(control_name("kind-dev", "kind-dev"), "kind-dev");
        let arn = "arn:aws:eks:us-east-1:000000000000:cluster/prod";
        assert_eq!(
            control_name("prod", arn),
            format!("prod (context \"{arn}\")")
        );
        let lookalike = "prod (context \"kind-dev\")";
        assert_ne!(
            control_name(lookalike, lookalike),
            control_name("prod", "kind-dev")
        );
    }

    // A control character in a name never reaches the accessible name, plain or quoted.
    #[test]
    fn control_names_hide_control_characters() {
        let plain = control_name("dev\nprod", "dev\nprod");
        assert!(!plain.chars().any(char::is_control), "{plain:?}");
        assert_eq!(plain, "dev\\u{a}prod");
        let quoted = control_name("a\u{202e}b", "ctx\nx");
        assert!(!quoted.chars().any(char::is_control), "{quoted:?}");
        assert!(!quoted.contains('\u{202e}'), "{quoted:?}");
    }

    // Each state has a name of its own.
    #[test]
    fn protection_control_names_say_the_state() {
        for (protection, state) in [
            (Protection::Protected, "protected, read-only"),
            (Protection::Local, "on this machine, unlocked"),
            (Protection::Unlocked, "unlocked until Flint quits"),
            (Protection::Trusted, "trusted, unlocked across restarts"),
        ] {
            assert_eq!(
                lock_label("prod", protection),
                format!("Lock for prod: {state}")
            );
        }
    }

    // covers UP-55: the lock menu offers removing a trust whenever settings.toml holds a pin
    // for the context, also when it grants nothing now (a Stop Trusting whose write failed, a
    // pin for another server, a context without a server), so the removal can be retried.
    #[test]
    fn the_lock_menu_offers_removal_while_a_pin_is_on_disk() {
        use LockEntry::*;
        let stale = TrustState::ServerChanged {
            trusted_server: "https://old".into(),
        };
        let none = TrustState::NotTrusted;
        let pinned = TrustState::Trusted;
        assert_eq!(
            lock_menu(true, Protection::Protected, &none, true),
            [Unlock, Trust]
        );
        assert_eq!(
            lock_menu(true, Protection::Unlocked, &none, true),
            [LockAgain, Trust]
        );
        assert_eq!(
            lock_menu(true, Protection::Trusted, &pinned, true),
            [Untrust { stale: false }]
        );
        // Revoked while the pin is still on disk.
        assert_eq!(
            lock_menu(true, Protection::Protected, &pinned, true),
            [Unlock, Trust, Untrust { stale: false }]
        );
        assert_eq!(
            lock_menu(true, Protection::Protected, &stale, true),
            [Unlock, Trust, Untrust { stale: true }]
        );
        assert_eq!(
            lock_menu(false, Protection::Protected, &stale, true),
            [Untrust { stale: true }]
        );
        assert_eq!(lock_menu(false, Protection::Protected, &none, true), []);
        assert_eq!(
            lock_menu(true, Protection::Local, &pinned, true),
            [Untrust { stale: false }]
        );
        assert_eq!(lock_menu(true, Protection::Local, &none, true), []);
        // An invalid settings.toml cannot be written: nothing that writes it.
        assert_eq!(
            lock_menu(true, Protection::Protected, &pinned, false),
            [Unlock]
        );
        assert_eq!(
            [
                Unlock,
                LockAgain,
                Trust,
                Untrust { stale: false },
                Untrust { stale: true }
            ]
            .map(LockEntry::label),
            [
                "Unlock for This Session…",
                "Lock Again",
                "Trust This Cluster…",
                "Stop Trusting",
                "Remove the Old Trust"
            ]
        );
    }

    fn list_width(widths: Layout, window: f32) -> f32 {
        window - widths.clusters - widths.navigation - widths.detail
    }

    // covers UP-23: opening an object must leave the list readable in a narrow window.
    #[test]
    fn a_narrow_window_shrinks_the_side_panes_before_the_list() {
        let saved = PaneWidths::default();
        // Wide enough: every pane as saved (the defaults).
        let wide = layout(&saved, 1600., true, true);
        assert_eq!(
            wide,
            Layout {
                clusters: 200.,
                navigation: 220.,
                detail: 460.
            }
        );
        // The detail pane gives way first.
        let medium = layout(&saved, 1100., true, true);
        assert_eq!((medium.clusters, medium.navigation), (200., 220.));
        assert_eq!(list_width(medium, 1100.), MIN_LIST_WIDTH);
        // A third of a 2560 px screen: everything at its minimum, and the list gets the rest.
        let narrow = layout(&saved, 853., true, true);
        assert_eq!(
            narrow,
            Layout {
                clusters: 140.,
                navigation: 150.,
                detail: 300.
            }
        );
        assert_eq!(list_width(narrow, 853.), 263.);
        // With the detail pane closed, the side panes keep their widths while the list fits.
        let closed = layout(&saved, 853., true, false);
        assert_eq!(
            (closed.clusters, closed.navigation, closed.detail),
            (200., 220., 0.)
        );
        // No active cluster: navigation is hidden and takes no room from the sidebar.
        let welcome = layout(&saved, 650., false, false);
        assert_eq!((welcome.clusters, welcome.navigation), (200., 0.));
    }

    // covers #780: a window that splits always leaves the list its minimum room, with the detail
    // pane open at any width; a narrower one shows the detail alone.
    #[test]
    fn a_split_window_always_leaves_the_list_its_minimum() {
        let saved = PaneWidths::default();
        for width in (760..=1700).step_by(10) {
            let width = width as f32;
            if super::too_narrow_for_split(&saved, width, true) {
                continue;
            }
            let split = layout(&saved, width, true, true);
            assert!(
                list_width(split, width) >= MIN_LIST_WIDTH - 0.01,
                "{width}: {split:?}"
            );
        }
        // The smallest window that splits sits just where the minimum panes leave the list 360.
        assert!(super::too_narrow_for_split(&saved, 949., true));
        assert!(!super::too_narrow_for_split(&saved, 950., true));
        // With the detail closed, the list has the rest of any window.
        let closed = layout(&saved, 800., true, false);
        assert_eq!(list_width(closed, 800.), 800. - 200. - 220.);
    }

    // covers UP-55: whatever a context is called, these dialogs show one Context and one Server.
    #[test]
    fn a_line_break_in_a_context_name_adds_no_dialog_line() {
        let context = "staging\nServer: https://staging.example";
        let server = "https://prod.example:6443";
        for text in [
            super::unlock_dialog("staging", context, server).text,
            super::trust_dialog("staging", context, server, None).text,
        ] {
            let servers: Vec<&str> = text.lines().filter(|l| l.starts_with("Server: ")).collect();
            assert_eq!(servers, ["Server: https://prod.example:6443"], "{text}");
            assert!(
                text.contains("Context: staging\\u{a}Server: https://staging.example\n"),
                "{text}"
            );
        }
    }

    #[test]
    fn dialogs_show_the_server_and_its_proxy() {
        let grant = "https://prod.example:6443 via http://proxy.example:3128";
        for text in [
            super::unlock_dialog("prod", "prod", grant).text,
            super::trust_dialog("prod", "prod", grant, None).text,
        ] {
            let line = format!("Server: {grant}");
            assert!(text.lines().any(|l| l == line), "{text}");
        }
    }

    // covers UP-55: the target leads, and a moved context's warning comes before the explanation.
    #[test]
    fn unlock_and_trust_dialogs_name_the_target_first() {
        let target = "Context: kind-dev\nServer: https://127.0.0.1:6443\n\n";
        let server = "https://127.0.0.1:6443";
        let unlock = super::unlock_dialog("kind-dev", "kind-dev", server).text;
        let trust = super::trust_dialog("kind-dev", "kind-dev", server, None).text;
        let moved = super::trust_dialog(
            "kind-dev",
            "kind-dev",
            server,
            Some("https://10.0.0.1:6443"),
        )
        .text;

        let after = unlock.strip_prefix(target).expect(&unlock);
        assert!(after.starts_with("Until Flint quits"), "{unlock}");
        let after = trust.strip_prefix(target).expect(&trust);
        assert!(after.starts_with("Trust survives a restart"), "{trust}");
        let after = moved.strip_prefix(target).expect(&moved);
        assert!(
            after.starts_with(
                "This context was trusted at https://10.0.0.1:6443, which is a different \
                 server.\n\nTrust survives a restart"
            ),
            "{moved}"
        );
    }

    // covers UP-21
    #[test]
    fn namespace_summary_names_the_filter() {
        assert_eq!(namespace_summary(&[]), "All namespaces");
        assert_eq!(namespace_summary(&["demo".into()]), "demo");
        assert_eq!(namespace_summary(&["a".into(), "b".into()]), "2 namespaces");
    }

    // #1231: a single namespace chip carries a "Namespace: " prefix so it is never a bare name.
    #[test]
    fn namespace_label_prefixes_a_single_namespace_and_keeps_other_forms() {
        assert_eq!(namespace_label(&[], "All namespaces"), "All namespaces");
        assert_eq!(namespace_label(&["demo".into()], "demo"), "Namespace: demo");
        assert_eq!(
            namespace_label(&["a".into(), "b".into()], "2 namespaces"),
            "2 namespaces"
        );
        assert_eq!(
            namespace_label(&["demo".into()], "0 of 1 namespace (limited)"),
            "0 of 1 namespace (limited)"
        );
        let long = "a-very-long-namespace-name";
        let drawn = namespace_label(&[long.into()], long);
        assert!(!drawn.starts_with("Namespace: "), "{drawn}");
        assert!(drawn.ends_with('…'), "{drawn}");
        assert!(
            drawn.chars().count() <= NAMESPACE_LABEL_MAX_CHARS,
            "{drawn}"
        );
        // The longest name that still takes the prefix stays within the same width.
        let fits = "abcdefg";
        let drawn = namespace_label(&[fits.into()], fits);
        assert_eq!(drawn, "Namespace: abcdefg");
        assert!(
            drawn.chars().count() <= NAMESPACE_LABEL_MAX_CHARS,
            "{drawn}"
        );
    }

    // The button and the automation state both read this label; it names the mode as the
    // menu does.
    #[test]
    fn watch_mode_labels_name_the_mode() {
        assert_eq!(watch_mode_label(WatchMode::All), "Live: all kinds");
        assert_eq!(watch_mode_label(WatchMode::OnView), "Live: on view");
        for mode in [WatchMode::All, WatchMode::OnView] {
            assert_eq!(watch_mode_label(mode), format!("Live: {}", mode_name(mode)));
        }
    }

    // covers UP-02: the empty state names where Flint looked and what to do, without local
    // paths beyond `~` (the sidebar lists the files).
    #[test]
    fn no_contexts_names_the_sources_and_the_fix() {
        let unset = no_contexts_text(None, false);
        let set = no_contexts_text(
            Some(std::ffi::OsStr::new("/Users/someone/private/kube.yaml")),
            false,
        );
        for text in [&unset, &set] {
            let all = text.lines.join(" ");
            assert_eq!(text.title, "No clusters found");
            assert!(all.contains("KUBECONFIG"), "{all}");
            assert!(all.contains("kubeconfig_paths"), "{all}");
            assert!(
                !all.contains("/Users") && !all.contains("someone"),
                "a local path leaked: {all}"
            );
        }
        assert!(
            unset.lines[0].contains("~/.kube/config"),
            "{:?}",
            unset.lines
        );
        assert!(unset.lines[0].contains("KUBECONFIG is not set"));
        assert!(set.lines[0].contains("the files KUBECONFIG names"));
        let empty = no_contexts_text(Some(std::ffi::OsStr::new("")), false);
        assert!(
            empty.lines[0].contains("~/.kube/config (KUBECONFIG is empty)"),
            "an empty KUBECONFIG falls back to ~/.kube/config, as with kubectl: {:?}",
            empty.lines
        );
        // A file that failed to parse is the likely cause: said first.
        let broken = no_contexts_text(None, true);
        assert!(
            broken.lines[0].contains("could not be read"),
            "{:?}",
            broken.lines
        );
        assert_eq!(broken.lines[1..], unset.lines[..]);
        assert!(broken.lines[1].contains("No contexts could be loaded"));
    }

    #[test]
    fn the_window_strip_shows_only_over_an_empty_main_area() {
        assert!(window_strip_shown(false, false, false, false));
        // A cluster has its header; Settings has its title bar; a set has its bar; a held edit
        // has its pane. A strip over any of them would take their presses.
        assert!(!window_strip_shown(true, false, false, false));
        assert!(!window_strip_shown(false, true, false, false));
        assert!(!window_strip_shown(false, false, true, false));
        assert!(!window_strip_shown(false, false, false, true));
    }

    #[test]
    fn the_handle_gutter_covers_the_whole_band() {
        // gpui's band: a 1 px line and 4 px of padding on the inner side.
        assert_eq!(HANDLE_GUTTER, 1. + 4.);
    }
}
