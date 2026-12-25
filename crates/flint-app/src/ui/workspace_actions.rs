//! The workspace's registered actions ([`crate::ui::registry`]): the sidebar, the header and
//! the main area, their handlers, and the guards the registry checks before dispatching. The
//! controls dispatch these actions, and the guards and handlers share their check functions, so
//! a click, a key, the palette and automation all take one path.
//!
//! The workspace also forwards the list's, the detail pane's, the navigation's, the dock's and
//! the active log or shell tab's actions to them, and installs their guards, so those work and
//! are checked wherever focus is.

use flint_core::settings::TrustState;
use flint_core::{
    ClusterSummary, ConnectionState, LogSubject, NavEntry, PodSet, Protection, WatchMode,
    WorkloadTarget,
};
use gpui_kit::base::actions::Cancel;
use gpui_kit::*;

use std::rc::Rc;

use super::super::helm_view::{HelmView, Link as HelmLink, Pane as HelmPane};
use super::super::registry::{
    ConnectHelmCluster, FocusHelmFilter, RefreshHelmReleases, SelectHelmRelease, ShowHelmDetails,
    ShowHelmHistory, ShowHelmManifest, ShowHelmValues, ToggleHelmProblemsOnly,
};
use super::namespace_summary;
use flint_core::compare::CompareTarget;
use flint_core::helm::HelmPin;
use flint_core::keep_watching::SessionKeepWatching;

use super::super::alert_center::inbox::{
    ClearAlertFilters, CloseAlertHistory, SetAlertFilter, ShowAlertHistory, ShowClusterAlerts,
    suppressions::{EndSuppression, ShowSuppressed, ToggleSuppressed},
};
use super::super::compare::{self, CompareView};
use super::super::confirm::{self, DialogText};
use super::super::detail::{DetailView, Opening, refused};
use super::super::dock::{Dock, DockTab, TabKey};
use super::super::fleet_plan::FleetChoice;
use super::super::fleet_view;
use super::super::focus::release_unfocused_input;
use super::super::keep_watching;
use super::super::list::ResourceList;
use super::super::log_view::{LogRequest, LogView};
use super::super::nav::NavPanel;
use super::super::palette::{
    self, ArgInput, Choice, ChoiceSource, CommandPalette, Mode, PaletteEvent,
};
use super::super::registry::{
    About, ActionError, ActionSpec, ActivateTab, AddNamespace, ApplyYamlEdit, Arg, ArgKind,
    BackToYamlEdit, Bind, CancelConnection, CancelYamlEdit, ChooseLogLevels, ChooseLogRange,
    ClearSelection, Close, CloseActiveTab, CloseDetail, CloseTab, CopyLines, CopyTabError,
    CopyText, CycleLogLevels, DefaultWatchAllKinds, DefaultWatchOpenViewsOnly, DragSelection,
    EditYaml, ExtendSelectionDown, ExtendSelectionUp, FocusClusterFilter, FocusFilter,
    FocusNextPane, FocusPreviousPane, FocusSearch, Forward, ForwardCurrent, GoBack, GoForward,
    GoToYamlProblem, Guards, Hide, HideOthers, JumpToEnd, JumpToStart, LeaveSearch, MaximizeDock,
    NextMatch, NextTab, NextYamlProblem, OnView, OpenContainerLogs, OpenContainerShell,
    OpenCrossClusterProblem, OpenHome, OpenHomeProblemList, OpenLogs, OpenNewLogs, OpenObject,
    OpenPodLogs, OpenPreviousLogs, OpenSelectedRow, OpenSelectorLogs, OpenShell, OpenShellLogs,
    OpenShellWithCommand, OpenView, PaneName, PasteText, PrevMatch, PrevTab, PreviousYamlProblem,
    ReconnectLogs, Refresh, RefreshExternalSecret, RefreshExternalSecretsBehindStore,
    ReloadYamlEdit, RestartShell, RetryConnection, RetryPodStream, ReviewYamlEdit, RunShellCommand,
    SaveLines, SaveLogs, SaveMatchingLines, SaveScope, SaveSelectedLines, ScrollPageDown,
    ScrollPageUp, ScrollTabsLeft, ScrollTabsRight, ScrollToBottom, ScrollToTop, SelectAllLines,
    SelectCluster, SelectFirst, SelectLast, SelectLine, SelectNext, SelectNextLine, SelectPrev,
    SelectPrevLine, SelectRow, SelectText, SetDockHeight, SetLogContext, SetLogRange, SetLogSince,
    SetNamespaces, SetPaneWidth, ShowAll, ShowAllNamespaces, ShowMetricsInstall, ShowOverview,
    ShowRowMenu, ShowTabList, ShowYaml, SortBy, SortByAscending, SortByDescending,
    ToggleAnnotations, ToggleClusterSidebar, ToggleClusterSwitcher, ToggleCommandPalette,
    ToggleExclude, ToggleGrouped, ToggleHomeHealthy, ToggleHomeLayout, ToggleHomeOrder,
    ToggleHomeProblems, ToggleLabels, ToggleLogRegex, ToggleManagedFields, ToggleMatchingOnly,
    ToggleNamespace, ToggleNavSection, ToggleNavigation, ToggleOldRevisions, TogglePause,
    ToggleProblemGroup, ToggleProblemsOnly, ToggleResourceSwitcher, ToggleSecretValue,
    ToggleSinceLastLookedCluster, ToggleSources, ToggleTabErrorDetails, ToggleTimestamps,
    ToggleWide, ToggleWrap, UseDefaultWatchMode, WatchAllKinds, WatchOpenViewsOnly,
};
use super::super::registry::{
    ApplyAcrossSet, ContinueFleetRun, DeleteAcrossSet, DismissFleetRun, FleetFromHomeProblem,
    RestartAcrossSet, ScaleAcrossSet, ShowFleetRun, StopFleetRun,
};
use super::super::registry::{
    BackToList, CancelSignIn, DisconnectCluster, DismissKubeconfigNotice, DismissRemovedCluster,
    Handler, KeepWatchingCluster, KeepWatchingForSession, ShowHelmReleases, StopWatchingCluster,
    StopWatchingForSession, StopWatchingMissingCluster, ToggleKeepWatching, UseSavedKeepWatching,
};
use super::super::registry::{
    ClearClusterTag, LockCluster, RenameCluster, SetClusterPinned, SetClusterTag, TrustCluster,
    UnlockCluster, UntrustCluster,
};
use super::super::registry::{
    ClearEndedForwards, CloseEndedTabs, CopyForwardAddress, CopyForwardUrl, DismissForwardFailures,
    ForwardPort, OpenForwardedPort, RestartPortForward, ShowClusterSessions, ShowForwardFailure,
    ShowPortForward, ShowPortForwards, StartPortForward, StopAllPortForwards, StopPortForward,
};
use super::super::registry::{
    ClearHomeFilters, CycleHomeCoverageFilter, CycleHomeSetFilter, CycleHomeSeverityFilter,
    FilterHomeCoverage, FilterHomeVersion, FocusHomeCluster, ShowHomeProblems, SortHomeTable,
    StopHomeSignIns, ToggleHomeHeldFilter,
};
use super::super::registry::{
    CollapseCompareRow, CompareObject, CopyComparePath, CopyCompareValue, CopyComparison,
    OpenCompare, PageDownCompareField, PageUpCompareField, RefreshCompare, ReopenCompareColumn,
    ScrollToCompareFieldEnd, ScrollToCompareFieldStart, SelectCompareRow, SelectNextCompareRow,
    SelectPreviousCompareRow, ToggleCompareRow, ToggleCompareSame, ToggleCompareStatus,
    ToggleCompareVolatile,
};
use super::super::registry::{
    CordonNode, DeleteObject, DismissWriteNotice, DismissWriteNotices, DrainNode, HoldReplicas,
    NamespacePickerNext, NamespacePickerPrevious, OpenNamespaceFilter, OpenWriteNotice,
    PauseAutoscaler, ProtectNode, RestartObject, ResumeAutoscaler, ResumeCronJob, ScaleObject,
    ShowDrainReport, StopFollowingRollout, StopFollowingRollouts, SuspendCronJob,
    ToggleWriteNotices, TriggerCronJob, UncordonNode, UndoRollout, UnprotectNode,
};
use super::super::registry::{NextProblem, PreviousProblem, SelectProblem, ToggleProblemSwitcher};
use super::super::registry::{
    OpenExternalSecretsKind, OpenExternalSecretsReadBy, ShowExternalSecretsOf,
    ShowMoreExternalSecrets, ToggleExternalSecretsGroup,
};
use super::super::registry::{OpenRelatedObject, ToggleIdentifiers};
use super::super::resource_actions::{self, ResourceAction};
use super::super::shell_dialog;
use super::super::terminal_view::TerminalView;
use super::super::ui_state;
use super::forwards::{Confirmed, STOP_WATCHING_QUESTION, SWITCH_QUESTION};
use super::on_screen::Without;
use super::recording::RecordingOffer;
use super::{MainPanes, Pane, Workspace, confirm_trust, confirm_unlock};

/// A guard: the view `$view` returns (`log`, `shell`, `detail`, `open_detail` or `list_wide`) is open and,
/// given `$check`, passes it. It expands to a closure that captures nothing, so it is the plain
/// `fn` the registry's [`Guards`] takes.
macro_rules! view_open {
    ($view:ident) => {
        |ws: &Workspace, cx: &App| $view(ws, cx).is_some()
    };
    ($view:ident, $check:expr) => {
        |ws: &Workspace, cx: &App| $view(ws, cx).is_some_and($check)
    };
}

/// A list's handlers without its Enter: it opens the selected row only when the rows have focus,
/// so with focus in the navigation or the detail pane the action is not available (and Enter
/// propagates), rather than reported as done when nothing opens.
struct NotOnRows<B>(B);

impl<B: Bind<ResourceList>> Bind<ResourceList> for NotOnRows<B> {
    fn bind<A: Action>(self, handler: Handler<ResourceList, A>) -> Self {
        if std::any::TypeId::of::<A>() == std::any::TypeId::of::<OpenSelectedRow>() {
            return self;
        }
        Self(self.0.bind(handler))
    }
}

/// A choice that may stop keeping a cluster watched, and with it end its port forwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopWatching {
    /// The saved choice off.
    Saved,
    /// Off for this session.
    Session,
    /// Back to the saved choice, from one for the session.
    UseSaved,
}

/// Why saving `on` for `cluster` would change nothing: what is saved, and what a choice for this
/// session does meanwhile.
fn saved_watch_refusal(cluster: &str, on: bool, session: Option<bool>, saved: bool) -> String {
    match (on, session) {
        (true, Some(false)) => format!(
            "{cluster} is already saved as kept watching and is off for this session: use Use \
             Saved Keep Watching Setting"
        ),
        (true, _) => format!("{cluster} is already kept watching"),
        (false, Some(true)) if !saved => format!(
            "{cluster} is watched for this session only, with nothing saved: use Stop Watching \
             Cluster For This Session"
        ),
        (false, _) => format!("{cluster} is not saved as kept watching"),
    }
}

impl Workspace {
    /// Every workspace action and its handler, for [`Bind`].
    pub fn bind_actions<B: Bind<Self>>(bind: B) -> B {
        let bind = Self::bind_recording_actions(Self::bind_row_actions(bind));
        let bind = Self::bind_set_log_actions(Self::bind_problem_menu_actions(bind));
        let bind = Self::bind_alert_actions(bind);
        bind.bind::<ToggleCommandPalette>(|this, _, window, cx| {
            this.toggle_palette_in(Mode::Actions, window, cx)
        })
        .bind::<ToggleResourceSwitcher>(Self::toggle_switcher)
        .bind::<ToggleClusterSwitcher>(|this, _, window, cx| {
            this.toggle_palette_in(Mode::Clusters, window, cx)
        })
        .bind::<ToggleProblemSwitcher>(|this, _, window, cx| {
            this.toggle_palette_in(Mode::Problems, window, cx)
        })
        .bind::<SelectProblem>(Self::select_problem)
        .bind::<NextProblem>(|this, _, window, cx| this.step_problem(1, window, cx))
        .bind::<PreviousProblem>(|this, _, window, cx| this.step_problem(-1, window, cx))
        .bind::<OpenObject>(Self::open_object)
        .bind::<OpenRelatedObject>(Self::open_related)
        .bind::<RefreshExternalSecret>(Self::refresh_external_secret)
        .bind::<RefreshExternalSecretsBehindStore>(Self::refresh_behind_store)
        .bind::<OpenExternalSecretsKind>(Self::open_external_secrets_kind)
        .bind::<OpenExternalSecretsReadBy>(Self::open_external_secrets_read_by)
        .bind::<ShowExternalSecretsOf>(|ws, a, _, cx| {
            ws.show_external_secrets_of(a.cluster.clone(), cx);
        })
        .bind::<ToggleExternalSecretsGroup>(|ws, a, _, cx| ws.toggle_external_secrets(&a.row, cx))
        .bind::<ShowMoreExternalSecrets>(|ws, a, _, cx| {
            ws.show_more_external_secrets(&a.list, cx);
        })
        .bind::<OpenHomeProblemList>(Self::open_home_problem_list)
        .bind::<OpenCrossClusterProblem>(Self::open_cross_cluster_problem)
        .bind::<FleetFromHomeProblem>(|this, action, window, cx| {
            fleet_view::home::request(this, action, window, cx)
        })
        .bind::<GoBack>(Self::go_back)
        .bind::<GoForward>(Self::go_forward)
        .bind::<BackToList>(Self::back_to_list)
        .bind::<FocusNextPane>(|this, _, window, cx| this.focus_pane(1, window, cx))
        .bind::<FocusPreviousPane>(|this, _, window, cx| this.focus_pane(-1, window, cx))
        .bind::<FocusClusterFilter>(|this, _, window, cx| this.focus_cluster_filter(window, cx))
        .bind::<About>(Self::about)
        .bind::<OpenHome>(|ws, _, window, cx| ws.open_home(window, cx))
        .bind::<ToggleHomeOrder>(|ws, _, _, cx| ws.toggle_home_order(cx))
        .bind::<ToggleHomeLayout>(|ws, _, _, cx| ws.toggle_home_layout(cx))
        .bind::<ToggleHomeHealthy>(|ws, _, _, cx| ws.toggle_home_healthy(cx))
        .bind::<CycleHomeSeverityFilter>(|ws, _, _, cx| ws.cycle_home_severity_filter(cx))
        .bind::<CycleHomeCoverageFilter>(|ws, _, _, cx| ws.cycle_home_coverage_filter(cx))
        .bind::<CycleHomeSetFilter>(|ws, _, _, cx| ws.cycle_home_set_filter(cx))
        .bind::<ToggleHomeHeldFilter>(|ws, _, _, cx| ws.toggle_home_held_filter(cx))
        .bind::<ClearHomeFilters>(|ws, _, _, cx| ws.clear_home_filters(cx))
        .bind::<StopHomeSignIns>(|ws, _, _, cx| ws.model.update(cx, |m, _| m.stop_sign_ins()))
        .bind::<SortHomeTable>(|ws, a, _, cx| ws.sort_home_table(&a.column, cx))
        .bind::<FilterHomeCoverage>(Self::filter_home_coverage)
        .bind::<FilterHomeVersion>(Self::filter_home_version)
        .bind::<FocusHomeCluster>(Self::focus_home_cluster)
        .bind::<ShowHomeProblems>(Self::show_home_problems)
        .bind::<ToggleProblemGroup>(|ws, a, window, cx| ws.toggle_problem_group(&a.row, window, cx))
        .bind::<ToggleSinceLastLookedCluster>(|ws, a, _, cx| {
            ws.toggle_since_last_looked_cluster(&a.cluster, cx);
        })
        .bind::<ToggleHomeProblems>(|ws, _, _, cx| ws.toggle_home_problems(cx))
        .bind::<SelectCluster>(Self::select_cluster)
        .bind::<ToggleKeepWatching>(Self::toggle_keep_watching)
        .bind::<KeepWatchingCluster>(|ws, a, window, cx| {
            ws.set_saved_watch(&a.cluster, true, a.server.as_deref(), window, cx);
        })
        .bind::<StopWatchingCluster>(|ws, a, window, cx| {
            ws.set_saved_watch(&a.cluster, false, None, window, cx);
        })
        .bind::<StopWatchingMissingCluster>(|ws, a, _, cx| ws.stop_missing_watch(&a.cluster, cx))
        .bind::<DismissKubeconfigNotice>(|ws, _, _, cx| ws.dismiss_kubeconfig_notice(cx))
        .bind::<DismissRemovedCluster>(|ws, _, _, cx| ws.dismiss_removed_cluster(cx))
        .bind::<KeepWatchingForSession>(|ws, a, _, cx| {
            ws.keep_watching_for_session(&a.cluster, cx);
        })
        .bind::<StopWatchingForSession>(|ws, a, window, cx| {
            let none = Confirmed::none();
            ws.stop_watching(&a.cluster, StopWatching::Session, &none, window, cx);
        })
        .bind::<UseSavedKeepWatching>(|ws, a, window, cx| {
            let none = Confirmed::none();
            ws.stop_watching(&a.cluster, StopWatching::UseSaved, &none, window, cx);
        })
        .bind::<DisconnectCluster>(Self::ask_disconnect)
        .bind::<CancelSignIn>(|ws, a, _, cx| {
            let cluster = a.cluster.clone();
            ws.model.update(cx, |m, _| m.cancel_sign_in(cluster));
        })
        .bind::<ShowHelmReleases>(Self::show_helm_releases)
        .bind::<RefreshHelmReleases>(|ws, _, window, cx| {
            ws.on_helm(cx, |view, cx| {
                view.refocus_from_find(window, cx);
                view.read_again(cx);
            });
        })
        .bind::<ConnectHelmCluster>(|ws, _, window, cx| {
            let Some(view) = ws.dock.read(cx).active_helm().cloned() else {
                return;
            };
            let cluster = view.read(cx).cluster().to_owned();
            view.update(cx, HelmView::read_again);
            ws.select_cluster(&SelectCluster { cluster }, window, cx);
        })
        .bind::<FocusHelmFilter>(|ws, _, window, cx| {
            ws.on_helm(cx, |view, cx| view.focus_filter(window, cx));
        })
        .bind::<ToggleHelmProblemsOnly>(|ws, _, _, cx| {
            ws.on_helm(cx, HelmView::toggle_problems);
        })
        .bind::<SelectHelmRelease>(|ws, a, _, cx| {
            ws.on_helm(cx, |view, cx| view.select_named(&a.namespace, &a.name, cx));
        })
        .bind::<ShowHelmDetails>(|ws, _, window, cx| {
            ws.on_helm(cx, |view, cx| {
                view.refocus_from_find(window, cx);
                view.set_pane(HelmPane::Details, cx);
            });
        })
        .bind::<ShowHelmHistory>(|ws, _, window, cx| {
            ws.on_helm(cx, |view, cx| {
                view.refocus_from_find(window, cx);
                view.set_pane(HelmPane::History, cx);
            });
        })
        .bind::<ShowHelmValues>(|ws, _, window, cx| {
            ws.on_helm(cx, |view, cx| {
                view.refocus_from_find(window, cx);
                view.set_pane(HelmPane::Values, cx);
            });
        })
        .bind::<ShowHelmManifest>(|ws, _, window, cx| {
            ws.on_helm(cx, |view, cx| {
                view.refocus_from_find(window, cx);
                view.set_pane(HelmPane::Manifest, cx);
            });
        })
        .bind::<OpenCompare>(Self::open_compare)
        .bind::<CompareObject>(Self::compare_object)
        .bind::<ForwardPort>(Self::forward_port)
        .bind::<ShowPortForwards>(Self::show_port_forwards)
        .bind::<ShowPortForward>(Self::show_port_forward)
        .bind::<ShowForwardFailure>(Self::show_forward_failure)
        .bind::<ClearEndedForwards>(Self::clear_ended_forwards)
        .bind::<CopyForwardAddress>(Self::copy_forward_address)
        .bind::<CopyForwardUrl>(Self::copy_forward_url)
        .bind::<ShowClusterSessions>(Self::show_cluster_sessions)
        .bind::<DismissForwardFailures>(Self::dismiss_forward_failures)
        .bind::<StartPortForward>(Self::start_port_forward)
        .bind::<StopPortForward>(Self::stop_port_forward)
        .bind::<RestartPortForward>(Self::restart_port_forward)
        .bind::<StopAllPortForwards>(Self::stop_all_port_forwards)
        .bind::<OpenForwardedPort>(Self::open_forwarded_port)
        .bind::<UnlockCluster>(Self::unlock_cluster)
        .bind::<SetClusterPinned>(|ws, action, _, cx| {
            if ws
                .check_cluster::<SetClusterPinned>(&action.cluster, cx)
                .is_ok()
            {
                ws.model.update(cx, |m, _| {
                    m.set_cluster_pinned(action.cluster.clone(), action.pinned)
                });
            }
        })
        .bind::<RenameCluster>(Self::rename_cluster)
        .bind::<SetClusterTag>(|this, action, _, cx| {
            this.write_cluster_tag::<SetClusterTag>(
                &action.cluster,
                action.endpoint,
                Some(action.tag),
                cx,
            )
        })
        .bind::<ClearClusterTag>(|this, action, _, cx| {
            this.write_cluster_tag::<ClearClusterTag>(&action.cluster, action.endpoint, None, cx)
        })
        .bind::<LockCluster>(Self::lock_cluster)
        .bind::<TrustCluster>(Self::trust_cluster)
        .bind::<UntrustCluster>(Self::untrust_cluster)
        .bind::<DeleteObject>(|this, _, window, cx| {
            resource_actions::request(this, ResourceAction::Delete, window, cx)
        })
        .bind::<ScaleObject>(|this, _, window, cx| {
            resource_actions::request(this, ResourceAction::Scale, window, cx)
        })
        .bind::<RestartObject>(|this, _, window, cx| {
            resource_actions::request(this, ResourceAction::RolloutRestart, window, cx)
        })
        .bind::<RestartAcrossSet>(|this, _, window, cx| {
            fleet_view::request(this, FleetChoice::RolloutRestart, window, cx)
        })
        .bind::<ScaleAcrossSet>(|this, _, window, cx| {
            fleet_view::request(this, FleetChoice::Scale, window, cx)
        })
        .bind::<ApplyAcrossSet>(|this, _, window, cx| {
            fleet_view::request(this, FleetChoice::ApplyYaml, window, cx)
        })
        .bind::<DeleteAcrossSet>(|this, _, window, cx| {
            fleet_view::request(this, FleetChoice::Delete, window, cx)
        })
        .bind::<ShowFleetRun>(|this, _, window, cx| fleet_view::show(this, window, cx))
        .bind::<StopFleetRun>(|this, _, _, cx| fleet_view::stop(this, cx))
        .bind::<ContinueFleetRun>(|this, _, window, cx| fleet_view::continue_run(this, window, cx))
        .bind::<DismissFleetRun>(|this, _, _, cx| fleet_view::dismiss(this, cx))
        .bind::<CordonNode>(|this, _, window, cx| {
            resource_actions::request(this, ResourceAction::Cordon, window, cx)
        })
        .bind::<UncordonNode>(|this, _, window, cx| {
            resource_actions::request(this, ResourceAction::Uncordon, window, cx)
        })
        .bind::<DrainNode>(|this, _, window, cx| {
            resource_actions::request(this, ResourceAction::Drain, window, cx)
        })
        .bind::<PauseAutoscaler>(|this, _, window, cx| {
            resource_actions::request(this, ResourceAction::Pause, window, cx)
        })
        .bind::<HoldReplicas>(|this, _, window, cx| {
            resource_actions::request(this, ResourceAction::HoldReplicas, window, cx)
        })
        .bind::<ResumeAutoscaler>(|this, _, window, cx| {
            resource_actions::request(this, ResourceAction::Resume, window, cx)
        })
        .bind::<ProtectNode>(|this, _, window, cx| {
            resource_actions::request(this, ResourceAction::Protect, window, cx)
        })
        .bind::<UnprotectNode>(|this, _, window, cx| {
            resource_actions::request(this, ResourceAction::Unprotect, window, cx)
        })
        .bind::<SuspendCronJob>(|this, _, window, cx| {
            resource_actions::request(this, ResourceAction::SuspendCronJob, window, cx)
        })
        .bind::<ResumeCronJob>(|this, _, window, cx| {
            resource_actions::request(this, ResourceAction::ResumeCronJob, window, cx)
        })
        .bind::<TriggerCronJob>(|this, _, window, cx| {
            resource_actions::request(this, ResourceAction::TriggerCronJob, window, cx)
        })
        .bind::<UndoRollout>(|this, _, window, cx| {
            resource_actions::request(this, ResourceAction::UndoRollout, window, cx)
        })
        .bind::<ShowDrainReport>(|this, _, window, cx| {
            let names = this.cluster_names(cx);
            resource_actions::show_drain_report(&names, window, cx)
        })
        .bind::<StopFollowingRollouts>(|_, _, window, cx| {
            crate::ui::write_follow::stop_in(window.window_handle().window_id(), cx)
        })
        .bind::<StopFollowingRollout>(|_, action, window, cx| {
            crate::ui::write_follow::stop_one(action.id, window.window_handle().window_id(), cx)
        })
        .bind::<DismissWriteNotices>(|_, _, _, cx| crate::ui::write_notices::dismiss_all(cx))
        .bind::<ToggleWriteNotices>(|_, _, _, cx| crate::ui::write_notices::toggle_all(cx))
        .bind::<OpenWriteNotice>(Self::open_write_notice)
        .bind::<DismissWriteNotice>(|_, action, _, cx| {
            crate::ui::write_notices::dismiss(action.id, cx)
        })
        .bind::<RetryConnection>(Self::retry_connection)
        .bind::<CancelConnection>(|this, _, _, cx| {
            if this.model.read(cx).can_cancel_connection() {
                this.model.update(cx, |model, _| model.cancel_connection());
            }
        })
        .bind::<super::super::registry::CopyConnectionError>(|this, _, _, cx| {
            if let Some(text) = this.model.read(cx).connection_error_to_copy() {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                this.show_copied("the error".to_owned(), cx);
            }
        })
        .bind::<WatchAllKinds>(|this, _, _, cx| this.set_watch_mode(true, Some(WatchMode::All), cx))
        .bind::<WatchOpenViewsOnly>(|this, _, _, cx| {
            this.set_watch_mode(true, Some(WatchMode::OnView), cx)
        })
        .bind::<UseDefaultWatchMode>(|this, _, _, cx| this.set_watch_mode(true, None, cx))
        .bind::<DefaultWatchAllKinds>(|this, _, _, cx| {
            this.set_watch_mode(false, Some(WatchMode::All), cx)
        })
        .bind::<DefaultWatchOpenViewsOnly>(|this, _, _, cx| {
            this.set_watch_mode(false, Some(WatchMode::OnView), cx)
        })
        .bind::<OpenView>(Self::open_view)
        .bind::<SetNamespaces>(Self::set_namespaces)
        .bind::<ShowMetricsInstall>(|this, _, window, cx| {
            this.show_overview(true, window, cx);
            if let Some((view, _)) = &this.dashboard {
                view.update(cx, |view, cx| view.show_install(cx));
            }
        })
        .bind::<ToggleNamespace>(Self::toggle_namespace)
        .bind::<AddNamespace>(Self::add_namespace)
        .bind::<ShowAllNamespaces>(|this, _, _, cx| {
            if this.shown_namespace_filter(cx).is_some() {
                this.set_namespace_filter(Vec::new(), cx)
            }
        })
        .bind::<OpenNamespaceFilter>(|this, _, _, cx| {
            this.namespace_popover_open = true;
            cx.notify();
        })
        .bind::<NamespacePickerNext>(|this, _, window, cx| {
            this.move_in_namespace_picker(true, window, cx)
        })
        .bind::<NamespacePickerPrevious>(|this, _, window, cx| {
            this.move_in_namespace_picker(false, window, cx)
        })
        .bind::<ToggleClusterSidebar>(|this, _, _, cx| {
            this.panes.clusters_collapsed = !this.panes.clusters_collapsed;
            this.save_panes_later(cx);
            cx.notify();
        })
        .bind::<ToggleNavigation>(Self::toggle_navigation)
        .bind::<MaximizeDock>(Self::toggle_dock_maximized)
        .bind::<SetPaneWidth>(Self::set_pane_width)
        .bind::<OpenSelectorLogs>(Self::open_selector_logs)
        .bind::<OpenShellWithCommand>(|ws, action, window, cx| {
            shell_dialog::open(ws, action, window, cx)
        })
        .bind::<OpenPodLogs>(Self::open_pod_logs)
        .bind::<OpenShellLogs>(|ws, _, window, cx| ws.open_shell_logs(window, cx))
        .bind::<OpenNewLogs>(|ws, _, window, cx| ws.open_new_logs(window, cx))
        .bind::<RetryPodStream>(Self::retry_pod_stream)
        .bind::<SetDockHeight>(|this, action, window, cx| match check_dock_height(action) {
            Ok(()) => {
                let height = f32::from(window.viewport_size().height);
                this.resize_dock(action.height, height, cx);
            }
            Err(e) => tracing::warn!("{e}"),
        })
    }

    /// Registers the workspace's actions on its root element, and forwards the open views'.
    pub(super) fn register_actions<E: InteractiveElement>(
        &self,
        element: E,
        cx: &Context<Self>,
    ) -> E {
        let element = Self::bind_actions(OnView::new(element, cx)).into_element();
        let listed = self.list.is_some();
        let rows = NotOnRows(ForwardCurrent::new(
            element,
            listed,
            cx,
            Self::reachable_list,
        ));
        let element = ResourceList::bind_actions(Without::<_, ShowRowMenu>::new(rows))
            .into_inner()
            .0
            .into_element();
        let element = ForwardCurrent::new(element, listed, cx, Self::drawn_list)
            .bind::<ShowRowMenu>(ResourceList::show_selected_row_menu)
            .into_element();
        // The detail pane follows the selected row, which may change between frames.
        let open = self.detail.is_some();
        let shown = ForwardCurrent::new(element, open, cx, |ws, cx| ws.shown_detail(cx).ok());
        let element = DetailView::bind_shown_actions(shown).into_element();
        let bound = ForwardCurrent::new(element, open, cx, |ws, _| ws.detail.as_ref());
        let element = DetailView::bind_bound_actions(bound).into_element();
        let element = Dock::bind_actions(Forward::new(element, Some(&self.dock))).into_element();
        // Close Dock Tab only while a tab is shown, so the Window menu's item is disabled
        // otherwise and Cmd-W falls through to Close Window.
        let shown = self.dock.read(cx).shown_tab().map(|_| self.dock.clone());
        let element =
            Dock::bind_shown_tab_actions(Forward::new(element, shown.as_ref())).into_element();
        let log = self.dock.read(cx).active_log().cloned();
        let element = LogView::bind_actions(Forward::new(element, log.as_ref())).into_element();
        let shell = self.dock.read(cx).active_terminal().cloned();
        let element =
            TerminalView::bind_actions(Forward::new(element, shell.as_ref())).into_element();
        let compare = self.dock.read(cx).active_compare().cloned();
        let element =
            CompareView::bind_actions(Forward::new(element, compare.as_ref())).into_element();
        NavPanel::bind_actions(Forward::new(element, Some(&self.nav))).into_element()
    }

    /// The guards the registry checks before dispatching: when each action is enabled, and
    /// whether its arguments would do anything. The handlers use the same checks.
    pub(super) fn guards(this: WeakEntity<Self>) -> Guards<Self> {
        let alerts_open = |ws: &Self, _: &App| ws.home.alerts.is_some();
        Self::recording_guards(Self::guard_row_actions(Guards::new(this)))
            .when::<SetAlertFilter>(alerts_open)
            .when::<ClearAlertFilters>(alerts_open)
            .when::<ShowAlertHistory>(alerts_open)
            .when::<ShowClusterAlerts>(|ws, _| ws.can_open_alerts())
            .when::<CloseAlertHistory>(alerts_open)
            .when::<ToggleSuppressed>(alerts_open)
            .when::<EndSuppression>(alerts_open)
            .when::<ShowSuppressed>(|ws, cx| {
                ws.can_open_alerts() && cx.has_global::<super::super::alert_center::Alerts>()
            })
            // macOS has these in its app menu; Linux desktops have nothing they would do.
            .when::<BackToList>(|ws, cx| ws.main_panes(cx) == MainPanes::DetailAlone)
            .when::<Hide>(|_, _| cfg!(target_os = "macos"))
            .when::<HideOthers>(|_, _| cfg!(target_os = "macos"))
            .when::<ShowAll>(|_, _| cfg!(target_os = "macos"))
            .add::<SelectCluster>(
                |_, _| true,
                |ws, a, cx| ws.check_cluster::<SelectCluster>(&a.cluster, cx),
            )
            .add::<StopWatchingMissingCluster>(
                |_, _| true,
                |ws, a, cx| ws.check_missing_watch(&a.cluster, cx),
            )
            .when::<DismissKubeconfigNotice>(|ws, cx| {
                !ws.model.read(cx).unread_files_to_show().is_empty()
            })
            .when::<DismissRemovedCluster>(|ws, cx| ws.model.read(cx).removed_active().is_some())
            .add::<ToggleKeepWatching>(Self::settings_ok, |ws, a, cx| {
                ws.check_cluster::<ToggleKeepWatching>(&a.cluster, cx)
            })
            .add::<KeepWatchingCluster>(Self::settings_ok, |ws, a, cx| {
                ws.check_saved_watch::<KeepWatchingCluster>(
                    &a.cluster,
                    true,
                    a.server.as_deref(),
                    cx,
                )
            })
            .add::<StopWatchingCluster>(Self::settings_ok, |ws, a, cx| {
                ws.check_saved_watch::<StopWatchingCluster>(&a.cluster, false, None, cx)
            })
            // Nothing is written: these need no readable settings.
            .add::<KeepWatchingForSession>(
                |_, _| true,
                |ws, a, cx| ws.check_cluster::<KeepWatchingForSession>(&a.cluster, cx),
            )
            .add::<StopWatchingForSession>(
                |_, _| true,
                |ws, a, cx| ws.check_cluster::<StopWatchingForSession>(&a.cluster, cx),
            )
            .add::<UseSavedKeepWatching>(
                |_, _| true,
                |ws, a, cx| ws.check_cluster::<UseSavedKeepWatching>(&a.cluster, cx),
            )
            .add::<DisconnectCluster>(|_, _| true, |ws, a, cx| ws.check_disconnect(&a.cluster, cx))
            .add::<CancelSignIn>(
                |_, _| true,
                |ws, a, cx| ws.check_cluster::<CancelSignIn>(&a.cluster, cx),
            )
            .add::<ShowHelmReleases>(
                |_, _| true,
                |ws, a, cx| ws.check_cluster::<ShowHelmReleases>(&a.cluster, cx),
            )
            .add::<UnlockCluster>(|_, _| true, |ws, a, cx| ws.unlock_target(a, cx).map(drop))
            .add::<SetClusterPinned>(Self::settings_ok, |ws, a, cx| {
                ws.check_cluster::<SetClusterPinned>(&a.cluster, cx)
            })
            .add::<RenameCluster>(Self::settings_ok, |ws, a, cx| {
                ws.check_cluster::<RenameCluster>(&a.cluster, cx)
            })
            .add::<SetClusterTag>(Self::settings_ok, |ws, a, cx| {
                ws.tag_server::<SetClusterTag>(&a.cluster, a.endpoint, cx)
                    .map(drop)
            })
            .add::<ClearClusterTag>(Self::settings_ok, |ws, a, cx| {
                ws.tag_server::<ClearClusterTag>(&a.cluster, a.endpoint, cx)
                    .map(drop)
            })
            .add::<LockCluster>(|_, _| true, |ws, a, cx| ws.check_lock(a, cx))
            .add::<TrustCluster>(Self::settings_ok, |ws, a, cx| {
                ws.trust_change(a, cx).map(drop)
            })
            .add::<UntrustCluster>(Self::settings_ok, |ws, a, cx| ws.check_untrust(a, cx))
            .when::<RetryConnection>(|ws, cx| ws.retry_enabled(cx))
            .when::<CancelConnection>(|ws, cx| ws.model.read(cx).can_cancel_connection())
            .when::<super::super::registry::CopyConnectionError>(|ws, cx| {
                ws.model.read(cx).connection_error_to_copy().is_some()
            })
            .when::<WatchAllKinds>(|ws, cx| ws.cluster.is_some() && ws.settings_ok(cx))
            .when::<WatchOpenViewsOnly>(|ws, cx| ws.cluster.is_some() && ws.settings_ok(cx))
            .when::<UseDefaultWatchMode>(|ws, cx| ws.cluster.is_some() && ws.settings_ok(cx))
            .when::<DefaultWatchAllKinds>(Self::settings_ok)
            .when::<DefaultWatchOpenViewsOnly>(Self::settings_ok)
            .add::<OpenView>(
                |ws, _| ws.cluster.is_some() || ws.sets.is_open(),
                |ws, a, cx| ws.check_open_view(a, cx),
            )
            .add::<OpenObject>(
                |ws, _| ws.cluster.is_some() || ws.sets.is_open(),
                |ws, a, cx| ws.check_open_object(a, cx),
            )
            .add::<OpenRelatedObject>(view_open!(detail), |ws, a, cx| {
                ws.related_target(a, cx)
                    .map(drop)
                    .map_err(ActionError::rejected::<OpenRelatedObject>)
            })
            .add::<RefreshExternalSecret>(
                |ws, _| ws.external_secrets.is_some(),
                |ws, a, cx| ws.refresh_one_target(a, cx).map(drop),
            )
            .add::<RefreshExternalSecretsBehindStore>(
                |ws, _| ws.external_secrets.is_some(),
                |ws, a, cx| ws.refresh_store_targets(a, cx).map(drop),
            )
            .add::<OpenExternalSecretsKind>(
                |ws, _| ws.external_secrets_open(),
                |ws, a, _| ws.external_secrets_kind(a).map(drop),
            )
            .add::<OpenExternalSecretsReadBy>(
                |ws, _| ws.external_secrets_open(),
                |ws, a, cx| ws.external_secrets_readers(a, cx).map(drop),
            )
            .add::<OpenHomeProblemList>(
                |ws, cx| ws.home_shown(cx),
                |ws, action, cx| ws.check_home_problem_list(action, cx).map(drop),
            )
            .add::<OpenCrossClusterProblem>(
                |ws, cx| ws.home_shown(cx) || ws.set_dashboard().is_some(),
                |ws, action, cx| ws.check_cross_cluster_problem(action, cx).map(drop),
            )
            .add::<FleetFromHomeProblem>(
                |ws, cx| ws.home_shown(cx),
                |ws, action, cx| {
                    fleet_view::home::can_start(ws, action, cx)
                        .map_err(ActionError::rejected::<FleetFromHomeProblem>)
                },
            )
            .when::<GoBack>(|ws, cx| ws.can_go_back(cx))
            .when::<GoForward>(|ws, cx| ws.can_go_forward(cx))
            .add::<SetNamespaces>(
                |ws, cx| ws.namespace_filter_applies(cx),
                |_, a, _| match a.namespaces.iter().any(|n| n.trim().is_empty()) {
                    true => Err(ActionError::rejected::<SetNamespaces>(
                        "empty namespace name",
                    )),
                    false => Ok(()),
                },
            )
            .add::<ToggleNamespace>(
                |ws, cx| ws.namespace_filter_applies(cx),
                |_, a, _| check_name::<ToggleNamespace>(&a.namespace),
            )
            .add::<AddNamespace>(
                |ws, cx| ws.namespace_filter_applies(cx),
                |_, a, _| check_name::<AddNamespace>(&a.namespace),
            )
            // Not on the Overview, where clearing the lists' filter would go unseen.
            .when::<ShowMetricsInstall>(|ws, _| ws.cluster.is_some())
            .when::<ShowAllNamespaces>(|ws, cx| {
                ws.namespace_filter_applies(cx) && ws.dashboard.is_none()
            })
            .when::<OpenNamespaceFilter>(|ws, cx| ws.namespace_filter_shown(cx))
            .when::<NamespacePickerNext>(|ws, _| ws.namespace_popover_open)
            .when::<NamespacePickerPrevious>(|ws, _| ws.namespace_popover_open)
            .when::<ToggleClusterSidebar>(|_, _| true)
            .when::<ToggleNavigation>(|_, _| true)
            .when::<MaximizeDock>(|ws, cx| ws.dock.read(cx).is_visible())
            .add::<SetPaneWidth>(|_, _| true, |ws, a, _| ws.check_pane_width(a))
            .add::<ToggleNavSection>(
                |ws, cx| ws.nav.read(cx).has_sections(),
                |ws, a, cx| ws.nav.read(cx).check_section(a),
            )
            // The list's.
            .when::<SelectPrev>(view_open!(list_wide))
            .when::<SelectNext>(view_open!(list_wide))
            .when::<SelectFirst>(view_open!(list_wide))
            .when::<SelectLast>(view_open!(list_wide))
            .when::<CloseDetail>(view_open!(list_wide))
            .when::<OpenSelectedRow>(view_open!(list_wide))
            .when::<FocusFilter>(view_open!(list_wide))
            .when::<ToggleWide>(|ws, cx| list_wide(ws, cx) == Some(true))
            .when::<ToggleOldRevisions>(|ws, cx| {
                ws.reachable_list(cx)
                    .is_some_and(|list| list.read(cx).has_old_revision_toggle())
            })
            .when::<ToggleProblemsOnly>(|ws, cx| {
                ws.reachable_list(cx)
                    .is_some_and(|list| list.read(cx).has_problem_filter())
            })
            .when::<super::super::list::combined::ToggleCombinedOldRevisions>(|ws, cx| {
                ws.reachable_set_list(cx)
                    .is_some_and(|list| list.read(cx).has_old_revisions_toggle())
            })
            .when::<super::super::list::combined::ToggleCombinedProblems>(|ws, cx| {
                ws.reachable_set_list(cx)
                    .is_some_and(|list| list.read(cx).has_problem_filter())
            })
            .when::<super::super::list::combined::ToggleGroupsWorstFirst>(|ws, cx| {
                ws.reachable_set_list(cx)
                    .is_some_and(|list| list.read(cx).has_problem_filter())
            })
            .add::<SelectRow>(view_open!(list_wide), |ws, a, cx| match &ws.list {
                Some(l) => l.read(cx).check_select_row(a),
                None => Err(ActionError::unavailable::<SelectRow>()),
            })
            .add::<SortBy>(view_open!(list_wide), |ws, a, cx| match &ws.list {
                Some(l) => l.read(cx).check_sort::<SortBy>(a),
                None => Err(ActionError::unavailable::<SortBy>()),
            })
            .add::<SortByAscending>(view_open!(list_wide), |ws, a, cx| match &ws.list {
                Some(l) => l.read(cx).check_sort::<SortByAscending>(&a.0),
                None => Err(ActionError::unavailable::<SortByAscending>()),
            })
            .add::<SortByDescending>(view_open!(list_wide), |ws, a, cx| match &ws.list {
                Some(l) => l.read(cx).check_sort::<SortByDescending>(&a.0),
                None => Err(ActionError::unavailable::<SortByDescending>()),
            })
            // The detail pane's: none acts while another view covers it.
            .when::<Refresh>(view_open!(detail))
            .when::<Close>(view_open!(detail))
            .when::<ShowOverview>(view_open!(detail))
            .when::<ShowYaml>(view_open!(detail))
            .when::<ToggleLabels>(view_open!(detail))
            .when::<ToggleIdentifiers>(view_open!(detail))
            .when::<ToggleAnnotations>(view_open!(detail))
            .when::<ToggleManagedFields>(view_open!(detail, DetailView::has_managed_fields))
            .when::<EditYaml>(view_open!(detail, DetailView::can_start_edit))
            .when::<ReviewYamlEdit>(view_open!(detail, DetailView::can_review_edit))
            .when::<ApplyYamlEdit>(view_open!(detail, DetailView::can_apply_edit))
            .when::<ReloadYamlEdit>(view_open!(detail, DetailView::can_reload_edit))
            .when::<BackToYamlEdit>(view_open!(detail, DetailView::can_go_back_to_edit))
            // Brings the edit in front first.
            .when::<CancelYamlEdit>(view_open!(open_detail, DetailView::can_cancel_edit))
            .when::<GoToYamlProblem>(view_open!(detail, DetailView::has_edit_problem))
            .when::<NextYamlProblem>(view_open!(detail, DetailView::has_several_edit_problems))
            .when::<PreviousYamlProblem>(view_open!(detail, DetailView::has_several_edit_problems))
            .add::<ToggleSecretValue>(view_open!(detail, DetailView::is_secret), |ws, a, cx| {
                match detail(ws, cx) {
                    Some(d) => d.check_secret_key(a),
                    None => Err(ActionError::unavailable::<ToggleSecretValue>()),
                }
            })
            // Logs and Shell act on the selected row, which the detail pane shows (UP-47).
            .when::<OpenLogs>(|ws, cx| {
                ws.sessions_open_here(cx)
                    && detail(ws, cx).is_some_and(|d| d.log_plan::<OpenLogs>(None, false).is_ok())
            })
            .when::<OpenPreviousLogs>(|ws, cx| {
                ws.sessions_open_here(cx)
                    && detail(ws, cx)
                        .is_some_and(|d| d.log_plan::<OpenPreviousLogs>(None, true).is_ok())
            })
            .add::<OpenContainerLogs>(
                |ws, cx| {
                    ws.sessions_open_here(cx)
                        && detail(ws, cx).is_some_and(|d| {
                            // Not on a deleted pane: its logs would go by a name reused since.
                            !d.container_log_choices().is_empty()
                                && d.log_plan::<OpenContainerLogs>(None, false).is_ok()
                        })
                },
                |ws, a, cx| match detail(ws, cx) {
                    Some(d) => d
                        .log_plan::<OpenContainerLogs>(Some(&a.container), a.previous)
                        .map(|_| ()),
                    None => Err(ActionError::unavailable::<OpenContainerLogs>()),
                },
            )
            // A pod or a workload's pods not known yet: Shell waits for them.
            .when::<OpenShell>(|ws, cx| {
                ws.sessions_open_here(cx)
                    && detail(ws, cx)
                        .is_some_and(|d| d.shell_check::<OpenShell>(None, None).is_ok())
            })
            .add::<OpenContainerShell>(
                |ws, cx| {
                    // Another container may take a shell while the default one is not running.
                    ws.sessions_open_here(cx)
                        && detail(ws, cx).is_some_and(|d| {
                            d.shell_check::<OpenContainerShell>(None, None).is_ok()
                                || d.shell_picker().is_some()
                        })
                },
                |ws, a, cx| match detail(ws, cx) {
                    Some(d) => {
                        d.shell_check::<OpenContainerShell>(Some(&a.container), a.pod.as_deref())
                    }
                    None => Err(ActionError::unavailable::<OpenContainerShell>()),
                },
            )
            .add::<OpenShellWithCommand>(
                // Unlike Shell it does not wait for the pod: its dialog names it.
                |ws, cx| {
                    shell_opens::<OpenShellWithCommand>(ws, detail(ws, cx), cx)
                        && detail(ws, cx).is_some_and(|d| d.shell_target(None).is_ok())
                },
                |ws, a, cx| match (detail(ws, cx), &a.container, &a.pod) {
                    // The dialog asks for the container, so the default one may be down.
                    (Some(_), None, None) => Ok(()),
                    (Some(d), container, pod) => {
                        d.shell_check::<OpenShellWithCommand>(container.as_deref(), pod.as_deref())
                    }
                    (None, ..) => Err(ActionError::unavailable::<OpenShellWithCommand>()),
                },
            )
            // Its dialog named the pod, whatever covers the pane since.
            .add::<RunShellCommand>(
                |ws, cx| shell_opens::<RunShellCommand>(ws, open_detail(ws, cx), cx),
                |ws, a, cx| match open_detail(ws, cx) {
                    Some(d) => d.bound_shell_check(a),
                    None => Err(ActionError::unavailable::<RunShellCommand>()),
                },
            )
            .when::<ForwardPort>(|ws, cx| {
                ws.sessions_open_here(cx)
                    && detail(ws, cx).is_some_and(|d| d.forward_check::<ForwardPort>().is_ok())
            })
            .when::<ShowPortForwards>(|_, _| true)
            .when::<ClearEndedForwards>(|ws, cx| {
                ws.forwards(cx)
                    .is_some_and(|view| view.read(cx).has_ended())
            })
            .add::<CopyForwardAddress>(
                |_, _| true,
                |ws, a, cx| {
                    ws.forward_address(a.id, cx)
                        .map(drop)
                        .ok_or_else(ActionError::unavailable::<CopyForwardAddress>)
                },
            )
            .add::<CopyForwardUrl>(
                |_, _| true,
                |ws, a, cx| {
                    ws.forward_http_url(a.id, cx)
                        .map(drop)
                        .ok_or_else(ActionError::unavailable::<CopyForwardUrl>)
                },
            )
            .add::<ShowClusterSessions>(
                |_, _| true,
                |ws, a, cx| {
                    ws.next_session_tab(&a.cluster, cx)
                        .map(drop)
                        .ok_or_else(ActionError::unavailable::<ShowClusterSessions>)
                },
            )
            .when::<ShowForwardFailure>(|ws, cx| !ws.forward_failures(cx).is_empty())
            .when::<DismissForwardFailures>(|ws, cx| !ws.forward_failures(cx).is_empty())
            .add::<ShowPortForward>(
                |_, _| true,
                |ws, a, cx| {
                    ws.has_forward(a.id, cx)
                        .then_some(())
                        .ok_or_else(ActionError::unavailable::<ShowPortForward>)
                },
            )
            .when::<StartPortForward>(Self::can_start_forward)
            .when::<StopAllPortForwards>(Self::any_forward_running)
            .add::<StopPortForward>(
                |_, _| true,
                |ws, a, cx| {
                    ws.has_forward(a.id, cx)
                        .then_some(())
                        .ok_or_else(ActionError::unavailable::<StopPortForward>)
                },
            )
            .add::<RestartPortForward>(
                |_, _| true,
                |ws, a, cx| {
                    ws.can_restart_forward(a.id, cx)
                        .then_some(())
                        .ok_or_else(ActionError::unavailable::<RestartPortForward>)
                },
            )
            .add::<OpenForwardedPort>(
                |_, _| true,
                |ws, a, cx| {
                    ws.forward_url(a.id, cx)
                        .map(drop)
                        .ok_or_else(ActionError::unavailable::<OpenForwardedPort>)
                },
            )
            // The resource actions act on the selected row, with the row menu's checks.
            .when::<DeleteObject>(|ws, cx| {
                resource_actions::available(ws, ResourceAction::Delete, cx).is_ok()
            })
            .when::<ScaleObject>(|ws, cx| {
                resource_actions::available(ws, ResourceAction::Scale, cx).is_ok()
            })
            .when::<RestartObject>(|ws, cx| {
                resource_actions::available(ws, ResourceAction::RolloutRestart, cx).is_ok()
            })
            .when::<PauseAutoscaler>(|ws, cx| {
                resource_actions::available(ws, ResourceAction::Pause, cx).is_ok()
            })
            .when::<HoldReplicas>(|ws, cx| {
                resource_actions::available(ws, ResourceAction::HoldReplicas, cx).is_ok()
            })
            .when::<ResumeAutoscaler>(|ws, cx| {
                resource_actions::available(ws, ResourceAction::Resume, cx).is_ok()
            })
            .when::<ProtectNode>(|ws, cx| {
                resource_actions::available(ws, ResourceAction::Protect, cx).is_ok()
            })
            .when::<UnprotectNode>(|ws, cx| {
                resource_actions::available(ws, ResourceAction::Unprotect, cx).is_ok()
            })
            .when::<SuspendCronJob>(|ws, cx| {
                resource_actions::available(ws, ResourceAction::SuspendCronJob, cx).is_ok()
            })
            .when::<ResumeCronJob>(|ws, cx| {
                resource_actions::available(ws, ResourceAction::ResumeCronJob, cx).is_ok()
            })
            .when::<TriggerCronJob>(|ws, cx| {
                resource_actions::available(ws, ResourceAction::TriggerCronJob, cx).is_ok()
            })
            .when::<UndoRollout>(|ws, cx| {
                resource_actions::available(ws, ResourceAction::UndoRollout, cx).is_ok()
            })
            .when::<RestartAcrossSet>(|ws, cx| {
                fleet_view::available(ws, FleetChoice::RolloutRestart, cx).is_ok()
            })
            .when::<ScaleAcrossSet>(|ws, cx| {
                fleet_view::available(ws, FleetChoice::Scale, cx).is_ok()
            })
            .when::<ApplyAcrossSet>(|ws, cx| {
                fleet_view::available(ws, FleetChoice::ApplyYaml, cx).is_ok()
            })
            .when::<DeleteAcrossSet>(|ws, cx| {
                fleet_view::available(ws, FleetChoice::Delete, cx).is_ok()
            })
            .when::<ShowFleetRun>(|ws, _| fleet_view::can_show(ws))
            .when::<StopFleetRun>(fleet_view::can_stop)
            .when::<ContinueFleetRun>(fleet_view::can_continue)
            .when::<DismissFleetRun>(fleet_view::can_dismiss)
            .when::<CordonNode>(|ws, cx| {
                resource_actions::available(ws, ResourceAction::Cordon, cx).is_ok()
            })
            .when::<UncordonNode>(|ws, cx| {
                resource_actions::available(ws, ResourceAction::Uncordon, cx).is_ok()
            })
            .when::<DrainNode>(|ws, cx| {
                resource_actions::available(ws, ResourceAction::Drain, cx).is_ok()
            })
            .when::<ShowDrainReport>(|_, cx| resource_actions::has_drain_result(cx))
            .when_in::<StopFollowingRollouts>(
                |_, cx| crate::ui::write_follow::is_following(cx),
                |_, _, window, cx| {
                    crate::ui::write_follow::is_following_in(window.window_handle().window_id(), cx)
                },
            )
            .when_in::<StopFollowingRollout>(
                |_, cx| crate::ui::write_follow::is_following(cx),
                |_, _, window, cx| {
                    crate::ui::write_follow::is_following_in(window.window_handle().window_id(), cx)
                },
            )
            .when::<DismissWriteNotices>(|_, cx| crate::ui::write_notices::any(cx))
            .when::<ToggleWriteNotices>(|_, cx| crate::ui::write_notices::many(cx))
            .when::<OpenWriteNotice>(|_, cx| crate::ui::write_notices::any(cx))
            .when::<DismissWriteNotice>(|_, cx| crate::ui::write_notices::any(cx))
            .when::<OpenCompare>(|ws, cx| ws.compare_check(cx).is_ok())
            .add::<CompareObject>(
                |_, _| true,
                |ws, a, cx| {
                    ws.check_compare_object(a, cx)
                        .map_err(ActionError::rejected::<CompareObject>)
                },
            )
            .when::<RefreshHelmReleases>(|ws, cx| ws.dock.read(cx).active_helm().is_some())
            .when::<ConnectHelmCluster>(|ws, cx| {
                let tab = ws.dock.read(cx).active_helm();
                tab.is_some_and(|view| view.read(cx).offers_connect())
            })
            .when::<SelectHelmRelease>(|ws, cx| ws.dock.read(cx).active_helm().is_some())
            .when::<FocusHelmFilter>(|ws, cx| ws.dock.read(cx).active_helm().is_some())
            .when::<ToggleHelmProblemsOnly>(|ws, cx| ws.dock.read(cx).active_helm().is_some())
            .when::<ShowHelmDetails>(|ws, cx| ws.dock.read(cx).active_helm().is_some())
            .when::<ShowHelmHistory>(|ws, cx| ws.dock.read(cx).active_helm().is_some())
            .when::<ShowHelmValues>(|ws, cx| ws.dock.read(cx).active_helm().is_some())
            .when::<ShowHelmManifest>(|ws, cx| ws.dock.read(cx).active_helm().is_some())
            .when::<RefreshCompare>(|ws, cx| ws.dock.read(cx).active_compare().is_some())
            .when::<ToggleCompareSame>(|ws, cx| ws.dock.read(cx).active_compare().is_some())
            .when::<ToggleCompareVolatile>(|ws, cx| ws.dock.read(cx).active_compare().is_some())
            .when::<ToggleCompareStatus>(|ws, cx| ws.dock.read(cx).active_compare().is_some())
            .when::<CopyComparison>(|ws, cx| {
                let shown = ws.dock.read(cx).active_compare();
                shown.is_some_and(|view| view.read(cx).can_copy())
            })
            .when::<SelectNextCompareRow>(|ws, cx| ws.dock.read(cx).active_compare().is_some())
            .when::<SelectPreviousCompareRow>(|ws, cx| ws.dock.read(cx).active_compare().is_some())
            .when::<ToggleCompareRow>(|ws, cx| ws.dock.read(cx).active_compare().is_some())
            .when::<CollapseCompareRow>(|ws, cx| ws.dock.read(cx).active_compare().is_some())
            .when::<PageUpCompareField>(|ws, cx| ws.dock.read(cx).active_compare().is_some())
            .when::<PageDownCompareField>(|ws, cx| ws.dock.read(cx).active_compare().is_some())
            .when::<ScrollToCompareFieldStart>(|ws, cx| ws.dock.read(cx).active_compare().is_some())
            .when::<ScrollToCompareFieldEnd>(|ws, cx| ws.dock.read(cx).active_compare().is_some())
            .when::<CopyComparePath>(|ws, cx| ws.compare_row_selected(cx))
            .add::<ReopenCompareColumn>(
                |ws, cx| ws.dock.read(cx).active_compare().is_some(),
                |ws, a, cx| {
                    let shown = ws.dock.read(cx).active_compare();
                    shown
                        .ok_or_else(|| "no comparison is shown".to_owned())
                        .and_then(|view| view.read(cx).check_reopen(a, cx))
                        .map_err(ActionError::rejected::<ReopenCompareColumn>)
                },
            )
            .add::<SelectCompareRow>(
                |ws, cx| ws.dock.read(cx).active_compare().is_some(),
                |ws, a, cx| {
                    let shown = ws.dock.read(cx).active_compare();
                    match shown.is_some_and(|view| view.read(cx).shows_row(&a.path)) {
                        true => Ok(()),
                        false => Err(ActionError::rejected::<SelectCompareRow>(format!(
                            "no field {:?} is shown",
                            a.path
                        ))),
                    }
                },
            )
            .add::<CopyCompareValue>(
                |ws, cx| {
                    let shown = ws.dock.read(cx).active_compare();
                    shown.is_some_and(|view| view.read(cx).has_open_field())
                },
                |ws, a, cx| {
                    let shown = ws.dock.read(cx).active_compare();
                    match shown.is_some_and(|view| view.read(cx).can_copy_value(&a.cluster)) {
                        true => Ok(()),
                        false => Err(ActionError::rejected::<CopyCompareValue>(format!(
                            "no value to copy from {:?} in the opened field",
                            a.cluster
                        ))),
                    }
                },
            )
            .add::<OpenSelectorLogs>(
                |ws, cx| ws.cluster.is_some() && ws.sessions_open_here(cx),
                |_, a, _| check_selector(a),
            )
            // On the workload tab's own cluster, whichever one is navigated.
            .add::<OpenPodLogs>(
                |ws, cx| {
                    ws.shown_workload_logs(cx)
                        .is_some_and(|(_, tab, _)| ws.sessions_blocked(&tab.cluster, cx).is_none())
                },
                |_, a, _| check_pod_logs(a),
            )
            .when::<OpenShellLogs>(view_open!(shell, TerminalView::offers_logs))
            .when::<OpenNewLogs>(view_open!(log, LogView::offers_new_logs))
            .add::<RetryPodStream>(
                |ws, cx| {
                    ws.shown_workload_logs(cx)
                        .is_some_and(|(_, tab, _)| ws.sessions_blocked(&tab.cluster, cx).is_none())
                },
                |_, a, _| check_pod_stream(a),
            )
            // The dock's.
            .when::<CloseActiveTab>(|ws, cx| {
                let dock = ws.dock.read(cx);
                dock.is_visible() && dock.active_id().is_some()
            })
            .when::<NextTab>(|ws, cx| {
                let dock = ws.dock.read(cx);
                dock.is_visible() && dock.tab_count() > 1
            })
            .when::<PrevTab>(|ws, cx| {
                let dock = ws.dock.read(cx);
                dock.is_visible() && dock.tab_count() > 1
            })
            .when::<ScrollTabsLeft>(|ws, cx| {
                let dock = ws.dock.read(cx);
                dock.is_visible() && dock.strip_fit().hidden_before() > 0
            })
            .when::<ScrollTabsRight>(|ws, cx| {
                let dock = ws.dock.read(cx);
                dock.is_visible() && dock.strip_fit().hidden_after() > 0
            })
            .when::<CloseEndedTabs>(|ws, cx| !ws.dock.read(cx).ended_tabs(cx).is_empty())
            .when::<ShowTabList>(|ws, cx| ws.dock.read(cx).tab_count() > 0)
            .when::<CopyTabError>(|ws, cx| ws.dock.read(cx).shown_error(cx).is_some())
            .when::<ToggleTabErrorDetails>(|ws, cx| ws.dock.read(cx).shown_error(cx).is_some())
            .when::<ReconnectLogs>(|ws, cx| restartable_here(ws, true, cx))
            // Not on a protected cluster: the tab says why, with Unlock… beside it.
            .when::<RestartShell>(|ws, cx| {
                restartable_here(ws, false, cx)
                    && shell(ws, cx).is_some_and(|s| s.restart_blocked().is_none())
            })
            .add::<ActivateTab>(
                |ws, cx| ws.dock.read(cx).tab_count() > 0,
                |ws, a, cx| ws.dock.read(cx).check_tab::<ActivateTab>(a.tab),
            )
            .add::<CloseTab>(
                |ws, cx| ws.dock.read(cx).tab_count() > 0,
                |ws, a, cx| ws.dock.read(cx).check_tab::<CloseTab>(a.tab),
            )
            .add::<SetDockHeight>(|ws, _| !ws.dock_maximized, |_, a, _| check_dock_height(a))
            // The active shell tab's.
            .when::<CopyText>(view_open!(shell, TerminalView::has_selection))
            .when::<PasteText>(view_open!(shell, TerminalView::is_live))
            .when::<ScrollPageUp>(view_open!(shell, TerminalView::can_scroll_back))
            .when::<ScrollToTop>(view_open!(shell, TerminalView::can_scroll_back))
            .when::<ScrollPageDown>(view_open!(shell, TerminalView::is_scrolled_back))
            .when::<ScrollToBottom>(view_open!(shell, TerminalView::is_scrolled_back))
            .add::<SelectText>(view_open!(shell), |ws, a, cx| match shell(ws, cx) {
                Some(t) => t.check_cells(a),
                None => Err(ActionError::unavailable::<SelectText>()),
            })
            // The active log tab's.
            .when::<TogglePause>(view_open!(log, LogView::can_pause))
            .when::<JumpToEnd>(view_open!(log, LogView::can_jump_to_end))
            .when::<JumpToStart>(view_open!(log, LogView::has_lines))
            .when::<ToggleTimestamps>(view_open!(log))
            .when::<ToggleWrap>(view_open!(log))
            .when::<ToggleSources>(view_open!(log, LogView::is_workload))
            .when::<ToggleGrouped>(view_open!(log, LogView::is_workload))
            .when::<ToggleMatchingOnly>(view_open!(log))
            .when::<ToggleExclude>(view_open!(log))
            .when::<CycleLogLevels>(view_open!(log))
            .add::<ChooseLogLevels>(view_open!(log), |_, a, _| {
                LogView::check_levels(a).map(|_| ())
            })
            .when::<ToggleLogRegex>(view_open!(log))
            .add::<SetLogContext>(view_open!(log), |_, a, _| LogView::check_context(a.lines))
            .add::<SetLogRange>(view_open!(log), |_, a, _| {
                LogView::check_range(a).map(|_| ())
            })
            .add::<ChooseLogRange>(view_open!(log), |_, a, _| {
                LogView::check_range_choice(a).map(|_| ())
            })
            .add::<SetLogSince>(view_open!(log), |_, a, _| {
                LogView::check_since(a).map(|_| ())
            })
            .when::<FocusSearch>(view_open!(log))
            .when::<NextMatch>(view_open!(log, LogView::has_matches))
            .when::<PrevMatch>(view_open!(log, LogView::has_matches))
            .when::<SelectPrevLine>(view_open!(log, LogView::has_lines))
            .when::<SelectNextLine>(view_open!(log, LogView::has_lines))
            .when::<ExtendSelectionUp>(view_open!(log, LogView::has_lines))
            .when::<ExtendSelectionDown>(view_open!(log, LogView::has_lines))
            .when::<SelectAllLines>(view_open!(log, LogView::has_lines))
            .when::<ClearSelection>(view_open!(log, LogView::is_selecting))
            .when::<LeaveSearch>(view_open!(log))
            .when::<CopyLines>(view_open!(log, LogView::has_selection))
            .when::<SaveLogs>(view_open!(log, |l| l.check_save(SaveScope::All).is_ok()))
            .when::<SaveMatchingLines>(view_open!(log, |l| l
                .check_save(SaveScope::Matches)
                .is_ok()))
            .when::<SaveSelectedLines>(view_open!(log, |l| l
                .check_save(SaveScope::Selection)
                .is_ok()))
            .add::<SaveLines>(view_open!(log, LogView::has_lines), |ws, a, cx| {
                match log(ws, cx) {
                    Some(l) => l.check_save(a.lines),
                    None => Err(ActionError::unavailable::<SaveLines>()),
                }
            })
            .add::<SelectLine>(view_open!(log, LogView::has_lines), |ws, a, cx| {
                match log(ws, cx) {
                    Some(l) => l.check_line::<SelectLine>(a.line),
                    None => Err(ActionError::unavailable::<SelectLine>()),
                }
            })
            .add::<DragSelection>(
                // A filter can hide every selected row mid-drag; the drag goes on to a row shown.
                view_open!(log, LogView::can_drag_selection),
                |ws, a, cx| match log(ws, cx) {
                    Some(l) => l.check_line::<DragSelection>(a.line),
                    None => Err(ActionError::unavailable::<DragSelection>()),
                },
            )
    }

    /// Toggles the requested palette mode, preserving the original focus when switching modes.
    pub(super) fn toggle_palette_in(
        &mut self,
        mode: Mode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (previous, contexts) = match self.palette.take() {
            Some((palette, _)) => {
                let (origin, same) = {
                    let palette = palette.read(cx);
                    (palette.origin(window), palette.mode() == mode)
                };
                self._switcher = Task::ready(());
                window.focus(&origin, cx);
                release_unfocused_input(window, cx);
                if same {
                    cx.notify();
                    return;
                }
                // Switching modes: no menu was open over the palette.
                (origin, None)
            }
            None => {
                // An open context menu, drop-down or popover (the namespace filter) is drawn
                // over the palette and could take a click meant for it: dismiss it first, as
                // Esc would. One that knows where focus was gives it back, and the palette runs
                // its actions from there; else (focus still on the closed menu) from the
                // workspace.
                let mut previous = window.focused(cx).unwrap_or_else(|| self.focus.clone());
                let mut contexts = window.context_stack();
                if contexts
                    .iter()
                    .any(|c| c.contains(POPUP_MENU) || c.contains(POPOVER_CONTENT))
                {
                    previous.dispatch_action(&Cancel, window, cx);
                    match window.focused(cx) {
                        Some(back) if back != previous => {
                            previous = back;
                            contexts = window.context_stack();
                        }
                        _ => {
                            previous = self.focus.clone();
                            let end = contexts
                                .iter()
                                .position(|c| c.contains(super::super::registry::WORKSPACE))
                                .map_or(0, |i| i + 1);
                            contexts.truncate(end);
                        }
                    }
                }
                (previous, Some(contexts))
            }
        };
        // A popover open while focus is elsewhere (the namespace filter's, after Focus Filter)
        // closes by its open state.
        self.namespace_popover_open = false;
        let palette = match mode {
            Mode::Actions | Mode::Clusters | Mode::Problems => {
                // Read while `previous` still has focus: the palette takes it next.
                let contexts = contexts.unwrap_or_else(|| window.context_stack());
                let this = cx.weak_entity();
                let choices: ChoiceSource = Rc::new(move |spec, arg, cx| match this.upgrade() {
                    Some(ws) => ws.read(cx).palette_choices(spec, arg, cx),
                    None => ArgInput::Text,
                });
                let fallback = self.focus.clone();
                cx.new(|cx| {
                    CommandPalette::new(previous, fallback, contexts, choices, mode, window, cx)
                })
            }
            Mode::Resources => self.new_switcher(previous, window, cx),
        };
        let dismissed = cx.subscribe_in(
            &palette,
            window,
            |this, _, event: &PaletteEvent, window, cx| match event {
                PaletteEvent::Dismissed => {
                    this.palette = None;
                    this._switcher = Task::ready(());
                    // Focus went back (or elsewhere): the palette's field must not stay the
                    // window's focused one.
                    release_unfocused_input(window, cx);
                    cx.notify();
                }
            },
        );
        // An open step's choices follow the clusters, discovery, the namespaces and the shown
        // pod; nothing new is fetched for it.
        let model = self.model.clone();
        let workspace = cx.entity();
        let shown = self.detail.clone();
        palette.update(cx, |palette, cx| {
            palette.watch(&model, cx);
            palette.watch(&workspace, cx);
            if let Some(detail) = &shown {
                palette.watch(detail, cx);
            }
        });
        self.palette = Some((palette.clone(), dismissed));
        if mode != Mode::Resources {
            // Listing reads the guards, which read this workspace: once this update is done.
            window.defer(cx, move |window, cx| {
                palette.update(cx, |palette, cx| palette.load(window, cx))
            });
        }
        cx.notify();
    }

    /// What the palette offers for an argument of an action: the values it can take now, or
    /// text to type.
    pub(in crate::ui) fn palette_choices(
        &self,
        spec: &ActionSpec,
        arg: &Arg,
        cx: &App,
    ) -> ArgInput {
        let model = self.model.read(cx);
        let choices = |items: Vec<Choice>| ArgInput::Choices {
            items,
            free: false,
            covers: None,
        };
        match arg.kind {
            ArgKind::Text if spec.name == SelectProblem::name_for_type() => {
                let (items, covers) = self.problem_choices(cx);
                ArgInput::Choices {
                    items,
                    free: false,
                    covers: Some(covers),
                }
            }
            ArgKind::Cluster => choices({
                let names = model.names();
                // Clearing is offered only where there is a tag to clear.
                let clearing = spec.name == ClearClusterTag::name_for_type();
                let clusters = if spec.name == SelectCluster::name_for_type() {
                    model.sidebar_rows("", &names)
                } else {
                    model.clusters.iter().collect()
                };
                clusters
                    .into_iter()
                    .filter(|c| !clearing || model.cluster_tag(c).is_some())
                    // Each of the two lists only the clusters it applies to.
                    .filter(|c| {
                        let on = if spec.name == KeepWatchingCluster::name_for_type() {
                            true
                        } else if spec.name == StopWatchingCluster::name_for_type() {
                            false
                        } else {
                            return true;
                        };
                        // A fallback shown for an unreadable kubeconfig file is not saved.
                        // Stopping only removes an entry by name, so it is always offered.
                        (c.confirmed || !on)
                            && model
                                .keep_watching(&c.info.name)
                                .is_some_and(|view| keep_watching::saves_on(view) == on)
                    })
                    .map(|c| {
                        let name = c.info.name.clone();
                        let short = names.of(&name);
                        Choice {
                            // The watch is saved for the server listed, or not at all.
                            bound: (spec.name == KeepWatchingCluster::name_for_type())
                                .then(|| c.info.grant_server())
                                .flatten()
                                .map(|server| ("server", server)),
                            aliases: Vec::new(),
                            detail: if spec.name == SelectCluster::name_for_type() {
                                Some(model.picker_detail(c, short != name))
                            } else {
                                (short != name).then(|| name.clone())
                            },
                            label: short,
                            value: name,
                        }
                    })
                    .collect()
            }),
            // Also one the user may not list (Add Namespace to Filter).
            ArgKind::Namespace => {
                // The filter's own actions follow the filter shown: a set's. Any other action
                // acts on the active cluster.
                let filter = spec.name == ToggleNamespace::name_for_type()
                    || spec.name == AddNamespace::name_for_type();
                let names = if filter {
                    self.namespace_names()
                } else {
                    self.namespaces.clone()
                };
                ArgInput::Choices {
                    items: names.into_iter().map(Choice::plain).collect(),
                    free: true,
                    covers: None,
                }
            }
            ArgKind::Kind if self.sets.is_open() && spec.name == OpenView::name_for_type() => {
                choices(self.set_kind_choices(cx))
            }
            ArgKind::Kind => {
                let sections = model
                    .active
                    .as_ref()
                    .and_then(|c| model.discovered(c))
                    .and_then(|d| d.discovery.as_ref())
                    .map(|d| d.navigation.sections.as_slice())
                    .unwrap_or_default();
                choices(
                    sections
                        .iter()
                        .flat_map(|s| &s.entries)
                        .filter(|e| e.listable)
                        .map(|e| Choice {
                            bound: None,
                            value: e.id.to_string(),
                            label: e.label.clone(),
                            aliases: e.aliases().map(str::to_owned).collect(),
                            detail: Some(e.id.to_string()),
                        })
                        .collect(),
                )
            }
            ArgKind::Column => choices(
                self.list
                    .as_ref()
                    .map(|l| l.read(cx).drawn_column_names())
                    .unwrap_or_default()
                    .into_iter()
                    .map(Choice::plain)
                    .collect(),
            ),
            // A shell opens only in a running app container of the pod a shell would use (a
            // workload's first ready pod), as the detail pane's picker offers.
            ArgKind::Container if spec.name == OpenContainerShell::name_for_type() => {
                let target = detail(self, cx).and_then(|d| d.shell_pod());
                choices(
                    target
                        .map(|pod| {
                            pod.containers
                                .iter()
                                .filter(|c| !pod.not_running.contains(c))
                                .map(|c| Choice {
                                    bound: None,
                                    value: c.clone(),
                                    label: c.clone(),
                                    aliases: Vec::new(),
                                    detail: (*c == pod.default).then(|| "default".to_owned()),
                                })
                                .collect()
                        })
                        .unwrap_or_default(),
                )
            }
            ArgKind::Container => choices(
                detail(self, cx)
                    .map(|d| d.container_log_choices())
                    .unwrap_or_default()
                    .iter()
                    .map(|c| Choice {
                        bound: None,
                        value: c.name.clone(),
                        label: c.name.clone(),
                        aliases: Vec::new(),
                        detail: c.init.then(|| "init".to_owned()),
                    })
                    .collect(),
            ),
            ArgKind::Choice(words) => choices(words.iter().copied().map(Choice::plain).collect()),
            ArgKind::Bool => choices(vec![
                Choice {
                    bound: None,
                    value: "true".into(),
                    label: "Yes".into(),
                    aliases: Vec::new(),
                    detail: None,
                },
                Choice {
                    bound: None,
                    value: "false".into(),
                    label: "No".into(),
                    aliases: Vec::new(),
                    detail: None,
                },
            ]),
            ArgKind::Text | ArgKind::Number | ArgKind::List => ArgInput::Text,
        }
    }

    /// About Flint: its version, in a dialog with only OK.
    fn about(&mut self, _: &About, window: &mut Window, cx: &mut Context<Self>) {
        confirm::open(window, cx, about_dialog(), |_, _| {});
    }

    /// Gives focus back after it left with a closed view (or a hidden dock): to the open list,
    /// or the workspace.
    pub(super) fn reclaim_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The picker's focused row left it (a namespace unchecked and not listed): it keeps focus,
        // and hands it to its first control as it draws. After this draw, since a focus change
        // during one schedules no frame.
        if self.namespace_popover_open && self.namespace_filter_shown(cx) {
            let lost = window.focused(cx);
            cx.defer_in(window, move |this, window, cx| {
                if window.focused(cx) != lost {
                    return;
                }
                if this.namespace_popover_open {
                    window.focus(&this.namespace_picker_focus, cx);
                    release_unfocused_input(window, cx);
                } else {
                    this.reclaim_focus(window, cx);
                }
            });
            return;
        }
        let focus = match &self.list {
            Some(list) => list.read(cx).focus_handle().clone(),
            None => self.focus_without_list(cx),
        };
        window.focus(&focus, cx);
        // A text field that had focus in the closed view (a list's filter, a log tab's search).
        release_unfocused_input(window, cx);
    }

    /// Where focus goes back to with no list open: the External Secrets screen, or the workspace.
    fn focus_without_list(&self, cx: &App) -> FocusHandle {
        self.external_secrets_focus(cx)
            .unwrap_or_else(|| self.focus.clone())
    }

    fn settings_ok(&self, cx: &App) -> bool {
        self.model.read(cx).settings_error.is_none()
    }

    /// Calls `changed` whenever the clusters' connections may have changed.
    pub(in crate::ui) fn observe_connections(
        &self,
        cx: &mut Context<Self>,
        changed: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> Subscription {
        cx.observe(&self.model, move |ws, _, cx| changed(ws, cx))
    }

    /// A guard on the connection `cluster` has now, for a write's dialogs.
    pub(in crate::ui) fn connection_guard(
        &self,
        cluster: &str,
        cx: &App,
    ) -> Option<super::super::write_binding::ConnectionGuard> {
        super::super::write_binding::ConnectionGuard::of(&self.model, cluster, cx)
    }

    /// The window's clusters, which every [`Self::connection_guard`] reads: what a dialog watches
    /// to say at once that one it is about changed.
    pub(in crate::ui) fn clusters_model(&self) -> Entity<super::super::clusters::ClustersModel> {
        self.model.clone()
    }

    /// Says why a confirmation closed by itself, and gives focus back if what held it is gone.
    pub(in crate::ui) fn confirmation_closed(
        &mut self,
        why: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.refuse_held(why, cx);
        if window.focused(cx).is_none() {
            let focus = self.list.as_ref().map_or_else(
                || self.focus_without_list(cx),
                |l| l.read(cx).focus_handle().clone(),
            );
            window.focus(&focus, cx);
        }
    }

    pub(in crate::ui) fn cluster_summary<'a>(
        &self,
        name: &str,
        cx: &'a App,
    ) -> Option<&'a ClusterSummary> {
        self.model
            .read(cx)
            .clusters
            .iter()
            .find(|c| c.info.name == name)
    }

    pub(super) fn check_cluster<A: Action>(&self, name: &str, cx: &App) -> Result<(), ActionError> {
        match self.cluster_summary(name, cx) {
            Some(_) => Ok(()),
            None => Err(ActionError::rejected::<A>(format!(
                "no kubeconfig context named {name}"
            ))),
        }
    }

    /// Whether `cluster` is protected (ADR-0015): Shell (and every later action that changes
    /// the cluster) is refused there, saying so. A context Flint does not know is protected.
    pub(in crate::ui) fn is_protected(&self, cluster: &str, cx: &App) -> bool {
        !self.model.read(cx).protection_of(cluster).allows_changes()
    }

    /// The context `cluster`, with its server: what unlocking and trusting pin.
    fn pinnable<A: Action>(&self, cluster: &str, cx: &App) -> Result<String, ActionError> {
        self.check_cluster::<A>(cluster, cx)?;
        let summary = self.cluster_summary(cluster, cx).expect("checked");
        summary
            .info
            .grant_server()
            .ok_or_else(|| ActionError::rejected::<A>("the context has no API server"))
    }

    /// [`UnlockCluster`]: a protected context with a server. Returns the server.
    fn unlock_target(&self, action: &UnlockCluster, cx: &App) -> Result<String, ActionError> {
        let server = self.pinnable::<UnlockCluster>(&action.cluster, cx)?;
        let why = match self.model.read(cx).protection_of(&action.cluster) {
            Protection::Protected => return Ok(server),
            Protection::Local => "the cluster is a known local cluster, so it is not protected",
            Protection::Unlocked => "the cluster is unlocked already",
            Protection::Trusted => "the cluster is trusted, so it is not protected",
        };
        Err(ActionError::rejected::<UnlockCluster>(why))
    }

    /// [`LockCluster`]: a cluster unlocked for this session.
    fn check_lock(&self, action: &LockCluster, cx: &App) -> Result<(), ActionError> {
        self.check_cluster::<LockCluster>(&action.cluster, cx)?;
        match self.model.read(cx).protection_of(&action.cluster) {
            Protection::Unlocked => Ok(()),
            Protection::Trusted => Err(ActionError::rejected::<LockCluster>(
                "the cluster is trusted; stop trusting it to protect it",
            )),
            _ => Err(ActionError::rejected::<LockCluster>(
                "the cluster is not unlocked for this session",
            )),
        }
    }

    /// [`TrustCluster`]: a context with a server, not trusted already. Returns the server and
    /// the one trusted before, if the context moved.
    fn trust_change(
        &self,
        action: &TrustCluster,
        cx: &App,
    ) -> Result<(String, Option<String>), ActionError> {
        if let Some(problem) = self.model.read(cx).settings_problem() {
            return Err(ActionError::rejected::<TrustCluster>(problem.refusal()));
        }
        let server = self.pinnable::<TrustCluster>(&action.cluster, cx)?;
        let model = self.model.read(cx);
        let summary = self.cluster_summary(&action.cluster, cx).expect("checked");
        if model.protection(summary) == Protection::Local {
            return Err(ActionError::rejected::<TrustCluster>(
                "the cluster is a known local cluster, so it is not protected",
            ));
        }
        match model.trust(summary) {
            // A pin whose removal failed after Stop Trusting does not count: trusting again
            // (after the confirmation) is how to make it count.
            TrustState::Trusted if model.protection(summary) == Protection::Trusted => Err(
                ActionError::rejected::<TrustCluster>("the cluster is trusted already"),
            ),
            TrustState::Trusted | TrustState::NotTrusted => Ok((server, None)),
            TrustState::ServerChanged { trusted_server } => Ok((server, Some(trusted_server))),
        }
    }

    /// [`UntrustCluster`]: a trusted context (or a stale trust).
    fn check_untrust(&self, action: &UntrustCluster, cx: &App) -> Result<(), ActionError> {
        if let Some(problem) = self.model.read(cx).settings_problem() {
            return Err(ActionError::rejected::<UntrustCluster>(problem.refusal()));
        }
        self.check_cluster::<UntrustCluster>(&action.cluster, cx)?;
        let summary = self.cluster_summary(&action.cluster, cx).expect("checked");
        match self.model.read(cx).trust(summary) {
            TrustState::NotTrusted => Err(ActionError::rejected::<UntrustCluster>(
                "the cluster is not trusted",
            )),
            _ => Ok(()),
        }
    }

    /// [`RetryConnection`]: the active cluster's connection or discovery failed.
    fn retry_enabled(&self, cx: &App) -> bool {
        let model = self.model.read(cx);
        let failed = model
            .active_cluster()
            .is_some_and(|c| matches!(c.state, ConnectionState::Failed(_)));
        let discovery_failed = model
            .active
            .as_ref()
            .and_then(|c| model.discovered(c))
            .is_some_and(|d| d.error.is_some() && d.discovery.is_none());
        failed || discovery_failed
    }

    fn check_open_view(&self, action: &OpenView, cx: &App) -> Result<(), ActionError> {
        if let Some(set) = &action.set
            && !self.set_is_open_as(set)
        {
            return Err(ActionError::rejected::<OpenView>(format!(
                "listed in {set}, which is not the open cluster set any more"
            )));
        }
        self.check_listed_on::<OpenView>(action.cluster.as_deref(), action.server.as_deref(), cx)?;
        match self.view_entry(&action.kind, cx) {
            Some(_) => Ok(()),
            None => {
                let who = if self.sets.is_open() {
                    "no cluster of the open set serves"
                } else {
                    "the active cluster does not serve"
                };
                Err(ActionError::rejected::<OpenView>(format!(
                    "{who} {} (or discovery has not finished)",
                    action.kind
                )))
            }
        }
    }

    /// Checks the requested width and whether the pane can be resized.
    fn check_pane_width(&self, action: &SetPaneWidth) -> Result<(), ActionError> {
        if !action.width.is_finite() || action.width <= 0. {
            return Err(ActionError::rejected::<SetPaneWidth>(
                "width must be positive",
            ));
        }
        if action.pane == PaneName::Detail && self.detail.is_none() {
            return Err(ActionError::rejected::<SetPaneWidth>(
                "no detail pane is open",
            ));
        }
        if Pane::from(action.pane)
            .collapsed_width(&self.panes)
            .is_some()
        {
            return Err(ActionError::rejected::<SetPaneWidth>(
                "the pane is collapsed",
            ));
        }
        Ok(())
    }

    /// Why log and shell sessions cannot open on `cluster` now (it is paused or not connected),
    /// if so. A cluster still connecting may: the object to act on is loading too.
    pub(in crate::ui) fn sessions_blocked(&self, cluster: &str, cx: &App) -> Option<String> {
        self.cluster_sessions_blocked(cluster, cx).or_else(|| {
            // A set's row also waits on what the set says of its member (a paused one, say):
            // the refusal `session_member` gives when the session is asked for.
            self.sets
                .member(cluster)
                .and_then(|_| self.set_row_refusal(cluster, cx))
        })
    }

    /// [`Self::sessions_blocked`] as the cluster's own connection says.
    pub(in crate::ui) fn cluster_sessions_blocked(
        &self,
        cluster: &str,
        cx: &App,
    ) -> Option<String> {
        let summary = self.cluster_summary(cluster, cx);
        // Only the words depend on the cause: whether this blocks is decided around it.
        let waiting = || {
            let cause = match summary.is_some_and(|c| self.model.read(cx).writes_paused(c)) {
                true => "a kubeconfig file can't be read, so ",
                false => "",
            };
            format!("{cause}{cluster} is waiting for its kubeconfig to be confirmed")
        };
        if summary.is_some_and(|c| self.model.read(cx).sessions_paused(c)) {
            return Some(waiting());
        }
        match summary.map(|c| &c.state) {
            Some(ConnectionState::Connected(_) | ConnectionState::Connecting) => None,
            // Already a short, safe summary (`ClusterError::summary`).
            Some(ConnectionState::Failed(error)) => {
                Some(format!("{cluster} is not connected: {error}"))
            }
            Some(ConnectionState::AwaitingConfirmation) => Some(waiting()),
            Some(ConnectionState::Disconnected) => Some(format!("{cluster} is not connected")),
            None => Some(format!("no kubeconfig context named {cluster}")),
        }
    }

    /// Whether sessions can open on the cluster of the object shown, or else the active one.
    fn sessions_open_here(&self, cx: &App) -> bool {
        let cluster = match &self.detail {
            Some(d) => Some(d.read(cx).object().cluster.clone()),
            None => self.cluster.clone(),
        };
        cluster.is_some_and(|c| self.sessions_blocked(&c, cx).is_none())
    }

    /// Opens the merged logs of the pods matching a label selector on the active cluster.
    fn open_selector_logs(
        &mut self,
        action: &OpenSelectorLogs,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(e) = check_selector(action) {
            let why = super::super::detail::reason(&e);
            self.refuse(refused(Opening::Logs, &why), cx);
            return;
        }
        let Some(cluster) = self.cluster.clone() else {
            self.refuse(refused(Opening::Logs, "no cluster is selected"), cx);
            return;
        };
        let request = LogRequest {
            cluster,
            subject: LogSubject::Workload(WorkloadTarget {
                namespace: action.namespace.trim().to_owned(),
                pods: PodSet::Selector(action.selector.trim().to_owned()),
                container: None,
            }),
            previous: false,
        };
        self.open_logs(request, true, window, cx);
    }

    /// The workload log tab the dock shows, if it is one: its id, its request and what it reads.
    fn shown_workload_logs(&self, cx: &App) -> Option<(u64, LogRequest, WorkloadTarget)> {
        let dock = self.dock.read(cx);
        let id = dock.shown_tab()?;
        let TabKey::Logs(request) = dock.tab(id)?.item(cx).tab_key() else {
            return None;
        };
        match request.subject.clone() {
            LogSubject::Workload(target) => Some((id, request, target)),
            LogSubject::Pod(_) => None,
        }
    }

    /// Opens one container's logs of a pod the shown workload tab reads, in a tab bound to the
    /// connection that tab's session uses: its set row's admitted definition, if any, and its
    /// server. Refused when the context changed since that tab opened, or the pod listed was
    /// replaced by another of the same name.
    fn open_pod_logs(&mut self, action: &OpenPodLogs, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(e) = check_pod_logs(action) {
            let why = super::super::detail::reason(&e);
            self.refuse(refused(Opening::Logs, &why), cx);
            return;
        }
        let Some((id, tab, workload)) = self.shown_workload_logs(cx) else {
            self.refuse(
                refused(Opening::Logs, "the dock shows no workload log tab"),
                cx,
            );
            return;
        };
        if let Some(reason) = self.sessions_blocked(&tab.cluster, cx) {
            self.refuse(refused(Opening::Logs, &reason), cx);
            return;
        }
        let dock = self.dock.read(cx);
        let (Some(DockTab::Logs(view)), Some((opened_on, repointed))) =
            (dock.tab(id), dock.tab_cluster(id))
        else {
            return;
        };
        let opened_on = opened_on.clone();
        let view = view.clone();
        if let Some(uid) = &action.uid
            && !view.read(cx).reads_pod(&action.pod, uid)
        {
            let why = format!(
                "{} is no longer the pod listed: it was replaced or removed",
                action.pod
            );
            self.refuse(refused(Opening::Logs, &why), cx);
            return;
        }
        let request = LogRequest {
            cluster: tab.cluster.clone(),
            subject: LogSubject::Pod(flint_core::LogTarget {
                namespace: workload.namespace,
                pod: action.pod.clone(),
                container: Some(action.container.clone()),
            }),
            previous: false,
        };
        // The context as it is now must be the one the workload tab opened on, whole. Else its pods
        // are another cluster's, or read as another user.
        let Some(on) = self.log_tab_on(repointed, &opened_on, &view, cx) else {
            let shown = self.cluster_names(cx).exact(&tab.cluster);
            let why = format!("{shown} has changed since this log tab opened");
            self.refuse(refused(Opening::Logs, &why), cx);
            return;
        };
        let member = self.sets.tab_pin(id).cloned();
        if member.is_some()
            && let Some(why) = self.set_row_refusal(&tab.cluster, cx)
        {
            self.refuse(refused(Opening::Logs, &why), cx);
            return;
        }
        match (&action.uid, request.subject.clone()) {
            (Some(uid), LogSubject::Pod(target)) => {
                let on = (on, uid.clone());
                self.open_pod_logs_read(request.cluster, target, member, on, window, cx);
            }
            _ => self.open_logs_read(request, member, on, window, cx),
        }
    }

    /// Opens the logs of the container the shown shell tab found no shell in: on the connection
    /// that shell was opened on, and of the pod it was opened in. Refused when the context changed
    /// since, its user or certificate authority at the same server too. The session checks both
    /// again, and reads nothing of a pod that took the name.
    fn open_shell_logs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let dock = self.dock.read(cx);
        let Some((id, view)) = dock.shown_tab().zip(dock.active_terminal()) else {
            return;
        };
        let view = view.read(cx);
        let Some(origin) = view.opened_on().filter(|_| view.offers_logs()).cloned() else {
            return;
        };
        let Some(pod) = origin.pod else {
            return;
        };
        let opened_on = (origin.read_on, pod);
        let shell = view.request().clone();
        let member = self.sets.tab_pin(id).cloned();
        let now = self
            .cluster_summary(&shell.cluster, cx)
            .and_then(|cluster| cluster.read_on());
        let refusal = self
            .sessions_blocked(&shell.cluster, cx)
            .or_else(|| {
                (now.as_ref() != Some(&opened_on.0)).then(|| {
                    let shown = self.cluster_names(cx).exact(&shell.cluster);
                    format!(
                        "{shown} has changed since this shell was opened. Open the logs from the \
                         pod"
                    )
                })
            })
            .or_else(|| {
                member.as_ref()?;
                self.set_row_refusal(&shell.cluster, cx)
            });
        if let Some(why) = refusal {
            self.refuse(refused(Opening::Logs, &why), cx);
            return;
        }
        let target = flint_core::LogTarget {
            namespace: shell.namespace,
            pod: shell.pod,
            container: shell.container,
        };
        self.open_pod_logs_read(shell.cluster, target, member, opened_on, window, cx);
    }

    /// Reads one failed stream of the shown workload tab again, in that tab's own session: so on
    /// the connection it opened on. Refused when the context changed since that tab opened, or
    /// the pod listed was replaced by another of the same name. No other stream restarts.
    fn retry_pod_stream(
        &mut self,
        action: &RetryPodStream,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(e) = check_pod_stream(action) {
            let why = super::super::detail::reason(&e);
            self.refuse(refused(Opening::Logs, &why), cx);
            return;
        }
        let Some((id, tab, _)) = self.shown_workload_logs(cx) else {
            self.refuse(
                refused(Opening::Logs, "the dock shows no workload log tab"),
                cx,
            );
            return;
        };
        if let Some(reason) = self.sessions_blocked(&tab.cluster, cx) {
            self.refuse(refused(Opening::Logs, &reason), cx);
            return;
        }
        let dock = self.dock.read(cx);
        let (Some(DockTab::Logs(view)), Some((opened_on, repointed))) =
            (dock.tab(id), dock.tab_cluster(id))
        else {
            return;
        };
        let (view, opened_on) = (view.clone(), opened_on.clone());
        if !view.read(cx).can_retry() {
            self.refuse(
                refused(
                    Opening::Logs,
                    "this log tab's stream has ended: reopen the logs to read it again",
                ),
                cx,
            );
            return;
        }
        if !view.read(cx).reads_pod(&action.pod, &action.uid) {
            let why = format!(
                "{} is no longer the pod listed: it was replaced or removed",
                action.pod
            );
            self.refuse(refused(Opening::Logs, &why), cx);
            return;
        }
        if self.log_tab_on(repointed, &opened_on, &view, cx).is_none() {
            let shown = self.cluster_names(cx).exact(&tab.cluster);
            let why = format!("{shown} has changed since this log tab opened");
            self.refuse(refused(Opening::Logs, &why), cx);
            return;
        }
        if self.sets.tab_pin(id).is_some()
            && let Some(why) = self.set_row_refusal(&tab.cluster, cx)
        {
            self.refuse(refused(Opening::Logs, &why), cx);
            return;
        }
        view.update(cx, |view, _| {
            view.retry_stream(&action.pod, &action.uid, &action.container);
        });
    }

    pub(super) fn select_cluster(
        &mut self,
        action: &SelectCluster,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_cluster_confirmed(action, &Confirmed::none(), window, cx);
    }

    /// [`Self::select_cluster`], again after `confirmed` was: every check runs again, and only a
    /// forward the question did not name asks again.
    fn select_cluster_confirmed(
        &mut self,
        action: &SelectCluster,
        confirmed: &Confirmed,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.with_confirmed(confirmed, |ws| {
            ws.select_cluster_checked(action, confirmed, window, cx)
        });
    }

    fn select_cluster_checked(
        &mut self,
        action: &SelectCluster,
        confirmed: &Confirmed,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.check_cluster::<SelectCluster>(&action.cluster, cx) {
            Ok(()) => {
                let (leaves, leaves_set) = self.selecting_leaves(&action.cluster, cx);
                let again = action.clone();
                // The edit first, as every other way out of a set asks: after its Discard the
                // question comes again with nothing left to ask about but the set, which
                // asking about the set first would ask a second time.
                if leaves
                    && self.asks_before_leaving(window, cx, {
                        let again = again.clone();
                        move |ws, window, cx| ws.select_cluster(&again, window, cx)
                    })
                {
                    return;
                }
                if leaves_set
                    && self.asks_before_leaving_set(window, cx, move |ws, window, cx| {
                        ws.select_cluster(&again, window, cx)
                    })
                {
                    return;
                }
                // Last. A first pick, and a pick of the selected cluster that leaves the set, end
                // forwards too.
                let mv = self.switch_move(&action.cluster, leaves_set);
                let again = action.clone();
                if self.asks_before_ending_forwards(
                    &mv,
                    &SWITCH_QUESTION,
                    confirmed,
                    window,
                    cx,
                    move |ws, confirmed, window, cx| {
                        ws.select_cluster_confirmed(&again, confirmed, window, cx)
                    },
                ) {
                    return;
                }
                self.expect_forward_ends(&mv, cx);
                self.pick_cluster(action, window, cx);
            }
            Err(e) => tracing::warn!("{e}"),
        }
    }

    /// Whether selecting `cluster` closes the open pane, and whether it leaves the open set.
    pub(super) fn selecting_leaves(&self, cluster: &str, cx: &App) -> (bool, bool) {
        let member = self.sets.has_member(Some(cluster));
        // Only a move that closes the pane: a set's member keeps it open.
        let leaves =
            self.cluster.as_deref() != Some(cluster) && !member && !self.edit_is_on(cluster, cx);
        // A cluster outside the open set leaves it, also when it is the active one.
        (leaves, self.sets.is_open() && !member)
    }

    /// Goes ahead with a pick of a cluster, once its questions are answered.
    pub(super) fn pick_cluster(
        &mut self,
        action: &SelectCluster,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.check_cluster::<SelectCluster>(&action.cluster, cx) {
            Ok(()) => {
                let leaves_set =
                    self.sets.is_open() && !self.sets.has_member(Some(&action.cluster));
                // The pick goes ahead: a click waiting on an earlier navigation is over.
                self.navigated(cx);
                // Selecting any cluster leaves Home, also for the active one's own view.
                self.leave_home();
                let cluster = action.cluster.clone();
                palette::note_cluster(&cluster, cx);
                // The sidebar's cursor follows the cluster picked, however it was picked.
                self.sidebar_cursor = Some(cluster.clone());
                let already_active = self.cluster.as_deref() == Some(cluster.as_str());
                // Asked for again, pinned to what was picked, if an activation still out undoes
                // it on arrival.
                if let Some(picked) = self.picked(&cluster, cx) {
                    self.home.activating(&picked);
                    self.model.update(cx, |m, _| m.picked = Some(picked));
                }
                // One that waits because its definition changed is connected by its own Connect
                // alone. Picking it where it is selected brings that up.
                let asks = already_active && self.model.read(cx).active_waits_for_connect();
                if !asks {
                    self.model.update(cx, |m, _| m.activate(cluster));
                }
                if leaves_set && already_active {
                    // The core ignores activating the active cluster, so nothing else closes the
                    // set: show what this cluster had before.
                    self.close_list(cx);
                    self.sync(window, cx);
                }
                if already_active {
                    // Nor does anything else close the Action Log over it.
                    self.leave_action_log(window, cx);
                }
                if asks {
                    self.bring_up_question(window, cx);
                }
            }
            Err(e) => tracing::warn!("{e}"),
        }
    }

    /// Why `cluster` is no longer what was `listed`: it shows another server, or one that no load
    /// confirmed. Nothing was listed for a menu item, which acts on what is shown now.
    fn listed_server_changed(
        &self,
        cluster: &str,
        listed: Option<&str>,
        cx: &App,
    ) -> Option<String> {
        let listed = listed?;
        let summary = self.cluster_summary(cluster, cx)?;
        if !summary.confirmed {
            Some(format!(
                "{cluster} is not confirmed: a kubeconfig file can't be read"
            ))
        } else if summary.info.grant_server().as_deref() != Some(listed) {
            Some(format!("{cluster} now points at a different server"))
        } else {
            None
        }
    }

    /// Whether `cluster` is still on the server it was listed on, and saving `on` for it would
    /// change what its Keep Watching toggle shows.
    fn check_saved_watch<A: Action>(
        &self,
        cluster: &str,
        on: bool,
        listed: Option<&str>,
        cx: &App,
    ) -> Result<(), ActionError> {
        self.check_cluster::<A>(cluster, cx)?;
        if let Some(why) = self.listed_server_changed(cluster, listed, cx) {
            return Err(ActionError::rejected::<A>(why));
        }
        match self.model.read(cx).keep_watching(cluster) {
            Some(view) if keep_watching::saves_on(view) != on => Err(ActionError::rejected::<A>(
                saved_watch_refusal(cluster, on, view.session, view.saved),
            )),
            _ => Ok(()),
        }
    }

    /// [`Self::toggle_keep_watching`] in one direction only: nothing happens if the toggle would
    /// now do the opposite of what was asked, or the cluster changed since it was listed.
    pub(in crate::ui) fn set_saved_watch(
        &mut self,
        cluster: &str,
        on: bool,
        listed: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.listed_server_changed(cluster, listed, cx).is_some() {
            return;
        }
        let view = self.model.read(cx).keep_watching(cluster);
        if view.is_none_or(|view| keep_watching::saves_on(view) != on) {
            return;
        }
        let toggle = ToggleKeepWatching {
            cluster: cluster.to_owned(),
        };
        self.toggle_keep_watching(&toggle, window, cx);
    }

    /// Turns keeping a cluster watched off, or on. This never lets a sign-in command run, which
    /// takes the cluster's background sign-in toggle. The core words any refusal.
    fn toggle_keep_watching(
        &mut self,
        action: &ToggleKeepWatching,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cluster = action.cluster.clone();
        let Some(view) = self.model.read(cx).keep_watching(&cluster).cloned() else {
            return;
        };
        if !keep_watching::saves_on(&view) {
            self.stop_watching(
                &cluster,
                StopWatching::Saved,
                &Confirmed::none(),
                window,
                cx,
            );
        } else if let Some(definition) = view.definition {
            self.recording_actions.offer = self
                .pinnable::<ToggleKeepWatching>(&cluster, cx)
                .ok()
                .map(|server| RecordingOffer {
                    cluster: cluster.clone(),
                    server,
                    definition,
                });
            self.model
                .update(cx, |m, _| m.set_keep_watching(cluster, Some(definition)));
        }
    }

    /// Whether `offer` still names the server and definition its click was made on.
    fn recording_offer_holds(&self, offer: &RecordingOffer, cx: &App) -> bool {
        let view = self.model.read(cx).keep_watching(&offer.cluster);
        view.is_some_and(|view| view.definition == Some(offer.definition))
            && self
                .pinnable::<ToggleKeepWatching>(&offer.cluster, cx)
                .is_ok_and(|server| server == offer.server)
    }

    /// Offer only after the saved watch lands. Session-only watches never write a preference.
    /// A refused click or a changed target drops the offer, so a later watch never shows it.
    pub(super) fn offer_auto_record(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(offer) = self.recording_actions.offer.take() else {
            return;
        };
        let model = self.model.read(cx);
        // The click cleared the last error and the core reports a refusal as one. An unrelated
        // error drops the offer too: it can still be turned on in Settings.
        if model.last_error.is_some() || !self.recording_offer_holds(&offer, cx) {
            return;
        }
        let settings = &model.settings;
        // An entry from before the click can already name this server: wait for the click's own.
        let landed = model
            .keep_watching(&offer.cluster)
            .is_some_and(|view| !keep_watching::saves_on(view))
            && settings
                .watched_cluster(&offer.cluster)
                .is_some_and(|watch| watch.server == offer.server);
        if !landed {
            self.recording_actions.offer = Some(offer);
            return;
        }
        if settings.auto_record(&offer.cluster, Some(&offer.server)) {
            return;
        }
        let shown = self.cluster_names(cx).with_real(&offer.cluster);
        let retention = settings.recording_retention();
        let days = retention.max_age.as_secs() / 86400;
        let per_recording = retention.max_recording_bytes / 1_000_000;
        let total = retention.max_total_bytes / 1_000_000;
        let dialog = DialogText {
            id: "offer-auto-record",
            title: "Record failures automatically".into(),
            text: format!(
                "While Keep Watching is on for {shown}, record crash loops, out-of-memory kills and failed Jobs. Flint stores logs, events and usage on this computer. Logs can contain secrets and personal data. Storage limits are {days} days, {per_recording} MB per recording and {total} MB total. Each recording covers up to 10 pods and stops 30 minutes after recovery. You can turn this off in Settings under Cluster overrides."
            ),
            ok: "Record failures automatically".into(),
            cancel: "Keep watching only".into(),
            default_cancel: true,
        };
        let workspace = cx.weak_entity();
        confirm::open(window, cx, dialog, move |_, cx| {
            let _ = workspace.update(cx, |ws, cx| {
                let model = ws.model.read(cx);
                if !ws.recording_offer_holds(&offer, cx)
                    || !model
                        .settings
                        .watched_cluster(&offer.cluster)
                        .is_some_and(|watch| watch.server == offer.server)
                {
                    ws.refuse(
                        "Keep Watching changed. Automatic recording was not enabled.".into(),
                        cx,
                    );
                    return;
                }
                let change = crate::ui::settings_auto_record::change(
                    &offer.cluster,
                    Some(offer.server.clone()),
                );
                let reply = model.core().write_settings(vec![change]);
                cx.spawn(async move |this, cx| {
                    if let Err(why) = reply.await {
                        let _ = this.update(cx, |ws, cx| {
                            ws.refuse(format!("Could not enable automatic recording: {why}"), cx)
                        });
                    }
                })
                .detach();
            });
        });
    }

    /// Turns keeping `cluster` watched on for this session only, without saving, for the
    /// definition and route its view shows: the core refuses it if either changed since. This
    /// lets no sign-in command run: that takes its background sign-in toggle.
    fn keep_watching_for_session(&mut self, cluster: &str, cx: &mut Context<Self>) {
        let Some(view) = self.model.read(cx).keep_watching(cluster) else {
            return;
        };
        let (Some(definition), Some(route)) = (view.definition, view.grant_route.clone()) else {
            return;
        };
        let choice = SessionKeepWatching::On { definition, route };
        let cluster = cluster.to_owned();
        self.model
            .update(cx, |m, _| m.set_session_keep_watching(cluster, choice));
    }

    /// No longer keeps `cluster` watched as `how` says, asking first when that ends port
    /// forwards. Enter cancels. Whether it ends them follows what the core does for that
    /// choice, whatever the status shown. Confirming goes through here again: a choice that no
    /// longer turns it off does nothing.
    fn stop_watching(
        &mut self,
        cluster: &str,
        how: StopWatching,
        confirmed: &Confirmed,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(view) = self.model.read(cx).keep_watching(cluster).cloned() else {
            return;
        };
        let ends = match how {
            // Toggled since: it would now turn it on.
            StopWatching::Saved if keep_watching::saves_on(&view) => return,
            // The saved choice off ends them unless a choice for the session keeps it watched
            // (`KeptGrants::saved_off` in flint-core).
            StopWatching::Saved => view.session != Some(true),
            // Off for the session ends its grant and forwards, whatever it showed.
            StopWatching::Session => true,
            // Back to the saved choice ends one kept for the session alone.
            StopWatching::UseSaved => view.session == Some(true) && !view.saved,
        };
        if ends {
            let mv = self.stop_watching_move(cluster);
            let again = cluster.to_owned();
            if self.asks_before_ending_forwards(
                &mv,
                &STOP_WATCHING_QUESTION,
                confirmed,
                window,
                cx,
                move |ws, confirmed, window, cx| {
                    ws.stop_watching(&again, how, confirmed, window, cx);
                },
            ) {
                return;
            }
            self.expect_forward_ends(&mv, cx);
        }
        // Stopped before its turn-on landed: that one no longer offers anything.
        let offer = &mut self.recording_actions.offer;
        offer.take_if(|offer| offer.cluster == cluster);
        let cluster = cluster.to_owned();
        let choice = match how {
            StopWatching::Saved => {
                self.model
                    .update(cx, |m, _| m.set_keep_watching(cluster, None));
                return;
            }
            StopWatching::Session => SessionKeepWatching::Off {
                route: view.grant_route.clone(),
            },
            StopWatching::UseSaved => SessionKeepWatching::UseSaved,
        };
        self.model
            .update(cx, |m, _| m.set_session_keep_watching(cluster, choice));
    }

    /// Runs `apply` on the Helm releases tab shown.
    pub(super) fn on_helm(
        &mut self,
        cx: &mut Context<Self>,
        apply: impl FnOnce(&mut HelmView, &mut Context<HelmView>),
    ) {
        if let Some(view) = self.dock.read(cx).active_helm().cloned() {
            view.update(cx, apply);
        }
    }

    /// Opens (or shows) the cluster's Helm releases tab, focused, and selects the release named,
    /// now or once the list holds it. Strictly read-only.
    pub(super) fn show_helm_releases(
        &mut self,
        action: &ShowHelmReleases,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_helm_releases_on(action, None, window, cx);
    }

    /// [`Self::show_helm_releases`], reading on the definition `pin` names when given one.
    pub(super) fn show_helm_releases_on(
        &mut self,
        action: &ShowHelmReleases,
        pin: Option<HelmPin>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(e) = self.check_cluster::<ShowHelmReleases>(&action.cluster, cx) {
            tracing::warn!("{e}");
            return;
        }
        let core = self.model.read(cx).core().clone();
        let cluster = action.cluster.clone();
        let key = TabKey::Helm(cluster.clone());
        let tab_cluster = self.tab_cluster(&key, cx);
        self.open_tab(
            key,
            tab_cluster,
            move |_, cx| DockTab::Helm(cx.new(|cx| HelmView::new(core, cluster, cx))),
            true,
            window,
            cx,
        );
        self.on_helm(cx, HelmView::opened_again);
        // A problem can show an existing tab. A new tab reads when its pin arrives.
        match pin {
            Some(pin) => self.on_helm(cx, |view, cx| view.pin_to(pin, cx)),
            None => self.on_helm(cx, HelmView::read_again),
        }
        if let (Some(namespace), Some(name)) = (&action.namespace, &action.name) {
            self.on_helm(cx, |view, cx| view.select_when_ready(namespace, name, cx));
        }
    }

    /// Whether the selected object can be compared across clusters now: `Err` says why not.
    pub(in crate::ui) fn compare_check(&self, cx: &App) -> Result<(), String> {
        let detail = self.shown_detail(cx)?;
        let origin = &detail.read(cx).object().cluster;
        self.compare_candidates(origin, cx).can_compare(origin)
    }

    /// Opens (or shows) the selected object's compare tab, focused. Strictly read-only.
    fn open_compare(&mut self, _: &OpenCompare, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(why) = self.compare_check(cx) {
            self.refuse(compare::refused(&why), cx);
            return;
        }
        let Some(detail) = self.detail_view() else {
            return;
        };
        let object = detail.read(cx).object().clone();
        let target = CompareTarget {
            kind: object.kind,
            namespace: object.namespace,
            name: object.name,
        };
        self.open_compare_of(object.cluster, target, None, window, cx);
    }

    /// Opens (or shows) the compare tab of the exact object a row's menu was opened on.
    fn compare_object(&mut self, a: &CompareObject, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(why) = self.check_compare_object(a, cx) {
            self.refuse(compare::refused(&why), cx);
            return;
        }
        self.open_compare_of(
            a.cluster.clone(),
            a.target(),
            a.problem.as_ref().map(|(_, peer)| peer.clone()),
            window,
            cx,
        );
    }

    fn open_compare_of(
        &mut self,
        origin: String,
        target: CompareTarget,
        peer: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let candidates = self.compare_candidates(&origin, cx);
        let problem_pair = peer.is_some();
        let clusters = peer.map_or_else(
            || candidates.columns(&origin),
            |peer| vec![origin.clone(), peer],
        );
        let scope = candidates.scope;
        let key = TabKey::Compare(origin.clone(), target.clone());
        let tab_cluster = self.tab_cluster(&key, cx);
        let model = self.model.clone();
        let (columns, opened_in) = (clusters.clone(), scope.clone());
        let id = self.open_tab(
            key,
            tab_cluster,
            move |_, cx| {
                DockTab::Compare(cx.new(|cx| {
                    CompareView::new(model, origin, target, columns, problem_pair, cx)
                        .scoped(opened_in)
                }))
            },
            true,
            window,
            cx,
        );
        // A tab already open may hold a column whose cluster has changed since.
        if let Some(DockTab::Compare(view)) = self.dock.read(cx).tab(id) {
            let view = view.clone();
            view.update(cx, |view, cx| {
                view.reopen(clusters, scope, problem_pair, cx)
            });
        }
    }

    /// Whether the compare tab shown has a field selected.
    fn compare_row_selected(&self, cx: &App) -> bool {
        let shown = self.dock.read(cx).active_compare();
        shown.is_some_and(|view| view.read(cx).has_cursor_row())
    }

    /// Tells each Helm tab how its cluster's connection is, so it reads once that is up.
    pub(in crate::ui) fn sync_helm_links(&mut self, cx: &mut Context<Self>) {
        let views: Vec<_> = self.dock.read(cx).helm_tabs().cloned().collect();
        for view in views {
            let link = HelmLink::of(self.cluster_summary(view.read(cx).cluster(), cx));
            view.update(cx, |view, cx| view.set_link(link, cx));
        }
    }

    /// Tells each open comparison which members one opened now would be kept to.
    pub(in crate::ui) fn sync_compare_members(&mut self, cx: &mut Context<Self>) {
        let views: Vec<_> = self.dock.read(cx).compare_tabs().cloned().collect();
        for view in views {
            let origin = view.read(cx).origin().to_owned();
            let members = self.compare_candidates(&origin, cx).scope;
            view.update(cx, |view, cx| view.set_members(members, cx));
        }
    }

    /// The clusters an object on `origin` can be compared across: the open set's current members
    /// when `origin` is a member of it, otherwise every cluster in kubeconfig.
    pub(in crate::ui) fn compare_candidates<'a>(
        &self,
        origin: &str,
        cx: &'a App,
    ) -> compare::CompareCandidates<'a> {
        let clusters = &self.model.read(cx).clusters;
        if let Some(set) = self.large_home_set(cx)
            && set.members.iter().any(|pin| pin.context == origin)
        {
            // A large set has no running list. Keep the comparison within its current
            // pins, including when a different combined list sits underneath Home.
            let members: Vec<_> = set
                .members
                .iter()
                .filter_map(|pin| {
                    let summary = self.cluster_summary(&pin.context, cx)?;
                    if !summary.confirmed
                        || !pin.matches(&pin.context, summary.info.server.as_deref()?)
                    {
                        return None;
                    }
                    if let Some(dashboard) = &self.home.dashboard
                        && !dashboard.pins.members.iter().any(|member| {
                            member.context() == pin.context && member.same_endpoint(summary)
                        })
                    {
                        return None;
                    }
                    Some(pin.context.as_str())
                })
                .collect();
            return compare::candidates(clusters, Some(&members));
        }
        let members = super::sets::sidebar_set_members(self.sets.running.as_ref())
            .filter(|_| self.sets.has_member(Some(origin)));
        compare::candidates(clusters, members.as_deref())
    }

    /// Opens the confirmation naming the context and its server; confirming unlocks it until
    /// Flint quits.
    fn unlock_cluster(
        &mut self,
        action: &UnlockCluster,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.unlock_target(action, cx) {
            Ok(server) => {
                let model = self.model.clone();
                let shown = self.cluster_names(cx).with_real(&action.cluster);
                confirm_unlock(window, cx, model, &shown, action.cluster.clone(), server);
            }
            Err(e) => tracing::warn!("{e}"),
        }
    }

    /// The core, for the resource actions' reviews and writes.
    pub(in crate::ui) fn core<'a>(&self, cx: &'a App) -> &'a flint_core::CoreHandle {
        self.model.read(cx).core()
    }

    /// Whether `cluster`'s discovery says `kind` can be deleted. Not known yet: no.
    pub(in crate::ui) fn kind_deletable(
        &self,
        cluster: &str,
        kind: &flint_core::KindId,
        cx: &App,
    ) -> bool {
        self.model
            .read(cx)
            .discovered(cluster)
            .and_then(|d| d.discovery.as_ref())
            .and_then(|d| d.kind(kind))
            .is_some_and(|k| k.supports("delete"))
    }

    /// Whether `cluster`'s discovery says it serves Karpenter v1's NodeClaims. Not known yet: no.
    pub(in crate::ui) fn karpenter_served(&self, cluster: &str, cx: &App) -> bool {
        use flint_core::karpenter_protect::{GROUP, NODE_CLAIMS};
        let claims = flint_core::KindId::new(GROUP, NODE_CLAIMS);
        self.model
            .read(cx)
            .discovered(cluster)
            .and_then(|d| d.discovery.as_ref())
            .is_some_and(|d| d.kind(&claims).is_some())
    }

    /// Where Scale reads and writes the replica count of `kind` on `cluster`, if it has Scale: a
    /// built-in kind always, a custom resource once discovery read its definition's paths.
    pub(in crate::ui) fn kind_scale_paths(
        &self,
        cluster: &str,
        kind: &flint_core::KindId,
        cx: &App,
    ) -> Option<flint_core::action_kinds::ScalePaths> {
        if flint_core::action_kinds::scales_built_in(kind) {
            return Some(flint_core::action_kinds::ScalePaths::built_in());
        }
        self.model
            .read(cx)
            .discovered(cluster)
            .and_then(|d| d.discovery.as_ref())
            .and_then(|d| d.kind(kind))
            .and_then(flint_core::KindInfo::scale_paths)
    }

    /// Holds the review being read for a resource action; a newer one replaces it.
    pub(in crate::ui) fn set_write_review(&mut self, review: Task<()>) {
        self._write_review = review;
    }

    /// What each cluster is called on screen.
    pub(in crate::ui) fn cluster_names(&self, cx: &App) -> flint_core::display::ClusterNames {
        self.model.read(cx).names()
    }

    /// Opens the dialog that names `action.cluster`, showing its context and server.
    fn rename_cluster(
        &mut self,
        action: &RenameCluster,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(e) = self.check_cluster::<RenameCluster>(&action.cluster, cx) {
            tracing::warn!("{e}");
            return;
        }
        let server = self
            .cluster_summary(&action.cluster, cx)
            .and_then(|c| c.info.server.clone());
        let model = self.model.clone();
        super::super::cluster_name::open(window, cx, model, action.cluster.clone(), server);
    }

    /// The server a colour tag for `cluster` is saved at: where it points now. Refused for a
    /// context with no server, or one that moved since `endpoint` was read.
    fn tag_server<A: Action>(
        &self,
        cluster: &str,
        endpoint: Option<u64>,
        cx: &App,
    ) -> Result<String, ActionError> {
        self.check_cluster::<A>(cluster, cx)?;
        let summary = self.cluster_summary(cluster, cx).expect("checked");
        if endpoint.is_some_and(|e| e != summary.endpoint) {
            return Err(ActionError::rejected::<A>(format!(
                "{cluster} now points at a different server"
            )));
        }
        summary
            .info
            .server
            .clone()
            .ok_or_else(|| ActionError::rejected::<A>(format!("{cluster} has no API server")))
    }

    /// The server the sidebar shows for `cluster` now, which a tag menu is drawn for.
    pub(in crate::ui) fn tag_menu_server(&self, cluster: &str, cx: &App) -> Option<String> {
        self.cluster_summary(cluster, cx)?.info.server.clone()
    }

    /// Sends the tag to the core, which writes it in order with every other settings change.
    fn write_cluster_tag<A: Action>(
        &mut self,
        cluster: &str,
        endpoint: Option<u64>,
        tag: Option<flint_core::settings::ClusterTag>,
        cx: &mut Context<Self>,
    ) {
        match self.tag_server::<A>(cluster, endpoint, cx) {
            Ok(server) => {
                let cluster = cluster.to_owned();
                self.model
                    .update(cx, |m, _| m.set_cluster_tag(cluster, server, tag));
            }
            Err(e) => tracing::warn!("{e}"),
        }
    }

    fn lock_cluster(&mut self, action: &LockCluster, _: &mut Window, cx: &mut Context<Self>) {
        match self.check_lock(action, cx) {
            Ok(()) => self.model.update(cx, |m, cx| m.lock(&action.cluster, cx)),
            Err(e) => tracing::warn!("{e}"),
        }
    }

    /// Opens the confirmation naming the context and its server (and the previous server, when
    /// the context moved); confirming trusts it.
    fn trust_cluster(
        &mut self,
        action: &TrustCluster,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.trust_change(action, cx) {
            Ok((server, previous)) => {
                let model = self.model.clone();
                let shown = self.cluster_names(cx).with_real(&action.cluster);
                confirm_trust(
                    window,
                    cx,
                    model,
                    &shown,
                    action.cluster.clone(),
                    server,
                    previous,
                );
            }
            Err(e) => tracing::warn!("{e}"),
        }
    }

    fn untrust_cluster(&mut self, action: &UntrustCluster, _: &mut Window, cx: &mut Context<Self>) {
        match self.check_untrust(action, cx) {
            Ok(()) => {
                let cluster = action.cluster.clone();
                self.model
                    .update(cx, |m, cx| m.untrust_cluster(cluster, cx));
            }
            Err(e) => tracing::warn!("{e}"),
        }
    }

    fn retry_connection(
        &mut self,
        _: &RetryConnection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.retry_enabled(cx) {
            self.retry(window, cx);
        } else {
            // Not ours to handle: let another binding of the same key (Refresh) have it.
            cx.propagate();
        }
    }

    /// The watch-mode menu: the active cluster's own mode (`None`: follow the default), or the
    /// default for all clusters.
    fn set_watch_mode(&mut self, own: bool, mode: Option<WatchMode>, cx: &mut Context<Self>) {
        if let Some(problem) = self.model.read(cx).settings_problem() {
            tracing::warn!("watch mode: {}", problem.refusal());
            return;
        }
        let Some((target, mode)) = watch_mode_change(own, mode, self.cluster.as_deref()) else {
            tracing::warn!("watch mode: no active cluster");
            return;
        };
        self.model.update(cx, |m, _| m.set_watch_mode(target, mode));
    }

    /// Opens a kind as clicking it in the navigation does.
    pub(super) fn open_view(
        &mut self,
        action: &OpenView,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(e) = self.check_open_view(action, cx) {
            tracing::warn!("{e}");
            return;
        }
        match self.view_entry(&action.kind, cx) {
            Some(entry) => {
                // Even the kind shown under Home: it comes to the front.
                self.leave_home();
                let open_already = match self.sets.running_kind() {
                    Some(kind) => *kind == entry.id,
                    None => self
                        .list
                        .as_ref()
                        .is_some_and(|list| *list.read(cx).kind() == entry.id),
                };
                let again = action.clone();
                if !open_already
                    && self.asks_before_leaving(window, cx, move |ws, window, cx| {
                        ws.open_view(&again, window, cx)
                    })
                {
                    return;
                }
                self.navigated(cx);
                self.open_kind(&entry, window, cx)
            }
            None => tracing::warn!("{}", self.check_open_view(action, cx).unwrap_err()),
        }
    }

    /// The entry a view of `kind` opens: from what the open set serves, and nothing else while a
    /// set is open, or from the active cluster.
    pub(in crate::ui) fn view_entry(&self, kind: &str, cx: &App) -> Option<NavEntry> {
        match self.nav.read(cx).set_kinds() {
            Some(set) => set.entry(kind),
            None => self.nav_entry(kind, cx),
        }
    }

    /// The active cluster's navigation entry for `kind`, named as `kubectl get` takes it (Kind,
    /// plural, singular or short name, optionally `.group`), through the core resolver.
    pub(in crate::ui) fn nav_entry(&self, kind: &str, cx: &App) -> Option<NavEntry> {
        let model = self.model.read(cx);
        let active = model.active.as_ref()?;
        let discovery = model.discovered(active)?.discovery.as_ref()?;
        discovery.nav_entry(kind).ok().cloned()
    }

    fn set_namespaces(&mut self, action: &SetNamespaces, _: &mut Window, cx: &mut Context<Self>) {
        if self.shown_namespace_filter(cx).is_none() {
            return;
        }
        let names = action
            .namespaces
            .iter()
            .map(|n| n.trim().to_owned())
            .filter(|n| !n.is_empty())
            .collect();
        let names = ui_state::normalize(names);
        // The Overview does not follow the filter, so the change is said here.
        if self.dashboard.is_some() && !self.sets.is_open() {
            let lists = namespace_summary(&names);
            self.show_note(format!("Saved namespace filter for lists: {lists}"), cx);
        }
        self.set_namespace_filter(names, cx);
    }

    fn toggle_namespace(
        &mut self,
        action: &ToggleNamespace,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(current) = self.shown_namespace_filter(cx) else {
            return;
        };
        let namespace = action.namespace.trim();
        if namespace.is_empty() {
            return;
        }
        let next = ui_state::toggle_namespace(&current, namespace);
        self.set_namespace_filter(next, cx);
    }

    /// Adds a namespace typed by name, as Enter in the filter's field does.
    pub(super) fn add_namespace(
        &mut self,
        action: &AddNamespace,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(mut next) = self.shown_namespace_filter(cx) else {
            return;
        };
        let namespace = action.namespace.trim();
        if namespace.is_empty() {
            return;
        }
        next.push(namespace.to_owned());
        self.set_namespace_filter(ui_state::normalize(next), cx);
    }

    /// Hides or restores navigation (also with no cluster open, where it takes effect once one
    /// is), moving focus if the pane being hidden held it.
    fn toggle_navigation(
        &mut self,
        _: &ToggleNavigation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.panes.navigation_collapsed = !self.panes.navigation_collapsed;
        if self.panes.navigation_collapsed
            && self
                .nav
                .read(cx)
                .focus_handle()
                .contains_focused(window, cx)
        {
            self.recover_focus(window, cx);
        }
        self.save_panes_later(cx);
        cx.notify();
    }

    /// Maximizes or restores the visible dock while preserving focus within it.
    fn toggle_dock_maximized(
        &mut self,
        _: &MaximizeDock,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let dock = self.dock.read(cx);
        if !dock.is_visible() {
            cx.propagate();
            return;
        }
        self.dock_maximized = !self.dock_maximized;
        if self.dock_maximized {
            self.namespace_popover_open = false;
            if !dock.has_focus(window, cx) {
                let focus = dock.visible_focus(cx);
                window.focus(&focus, cx);
                release_unfocused_input(window, cx);
            }
        }
        cx.notify();
    }

    /// Sets a pane's width, as dragging its edge does (same limits, same delayed save).
    fn set_pane_width(
        &mut self,
        action: &SetPaneWidth,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(e) = self.check_pane_width(action) {
            tracing::warn!("{e}");
            return;
        }
        let window_width = f32::from(window.viewport_size().width);
        self.resize_pane(Pane::from(action.pane), action.width, window_width, cx);
    }
}

/// The detail pane, if one is open and nothing covers it: what its actions act on.
fn detail<'a>(ws: &Workspace, cx: &'a App) -> Option<&'a DetailView> {
    ws.shown_detail(cx).ok().map(|d| d.read(cx))
}

/// The detail pane, covered or not: for the actions of [`DetailView::bind_bound_actions`].
fn open_detail<'a>(ws: &Workspace, cx: &'a App) -> Option<&'a DetailView> {
    ws.detail.as_ref().map(|d| d.read(cx))
}

/// Whether a shell can open on the object of `detail`, in some container, as for Open Container
/// Shell.
fn shell_opens<A: Action>(ws: &Workspace, detail: Option<&DetailView>, cx: &App) -> bool {
    ws.sessions_open_here(cx)
        && detail
            .is_some_and(|d| d.shell_check::<A>(None, None).is_ok() || d.shell_picker().is_some())
}

/// Whether the dock's shown tab can start its log (`logs`) or shell session again. Not while its
/// cluster is paused; one that is only disconnected stays available, and running it says why.
fn restartable_here(ws: &Workspace, logs: bool, cx: &App) -> bool {
    let dock = ws.dock.read(cx);
    dock.restartable(logs, cx)
        .and_then(|id| dock.tab(id))
        .is_some_and(|tab| {
            let key = tab.item(cx).tab_key();
            !ws.cluster_summary(key.context(), cx).is_some_and(|c| {
                c.state == ConnectionState::AwaitingConfirmation
                    || ws.model.read(cx).sessions_paused(c)
            })
        })
}

/// The shell tab the dock shows, if it is visible and shows one.
fn shell<'a>(ws: &Workspace, cx: &'a App) -> Option<&'a TerminalView> {
    ws.dock.read(cx).active_terminal().map(|t| t.read(cx))
}

/// The log tab the dock shows, if it is visible and shows one.
fn log<'a>(ws: &Workspace, cx: &'a App) -> Option<&'a LogView> {
    ws.dock.read(cx).active_log().map(|l| l.read(cx))
}

/// [`OpenPodLogs`] names a pod and a container.
fn check_pod_logs(action: &OpenPodLogs) -> Result<(), ActionError> {
    if action.pod.trim().is_empty() || action.container.trim().is_empty() {
        return Err(ActionError::rejected::<OpenPodLogs>(
            "give the pod and its container",
        ));
    }
    Ok(())
}

/// [`RetryPodStream`] names a pod, its uid and a container.
fn check_pod_stream(action: &RetryPodStream) -> Result<(), ActionError> {
    if [&action.pod, &action.container, &action.uid]
        .iter()
        .any(|text| text.trim().is_empty())
    {
        return Err(ActionError::rejected::<RetryPodStream>(
            "give the pod, its uid and its container",
        ));
    }
    Ok(())
}

/// [`OpenSelectorLogs`] takes a namespace and a selector that selects something: an empty
/// one would follow every pod in the namespace.
fn check_selector(action: &OpenSelectorLogs) -> Result<(), ActionError> {
    if action.namespace.trim().is_empty() {
        return Err(ActionError::rejected::<OpenSelectorLogs>(
            "empty namespace name",
        ));
    }
    if action.selector.trim().is_empty() {
        return Err(ActionError::rejected::<OpenSelectorLogs>(
            "empty label selector",
        ));
    }
    Ok(())
}

/// [`SetDockHeight`] takes a positive height.
fn check_dock_height(action: &SetDockHeight) -> Result<(), ActionError> {
    if action.height.is_finite() && action.height > 0. {
        Ok(())
    } else {
        Err(ActionError::rejected::<SetDockHeight>(
            "height must be positive",
        ))
    }
}

/// The key context gpui-component's context menus and drop-downs draw their entries in.
const POPUP_MENU: &str = "PopupMenu";
/// The key context of an open popover's content (the namespace filter's), which Cancel
/// dismisses, giving focus back.
const POPOVER_CONTENT: &str = "PopoverContent";

/// What About Flint says.
pub(in crate::ui) fn about_dialog() -> DialogText {
    DialogText {
        title: "Flint".into(),
        text: format!(
            "Version {}. A native Kubernetes desktop manager.",
            env!("CARGO_PKG_VERSION")
        ),
        ok: "OK".into(),
        cancel: String::new(),
        id: "about-text",
        default_cancel: false,
    }
}

/// Whether a list is open and in reach, and whether its kind has `-o wide` columns.
fn list_wide(ws: &Workspace, cx: &App) -> Option<bool> {
    ws.reachable_list(cx).map(|l| l.read(cx).has_wide_columns())
}

/// A namespace name, trimmed, must not be empty.
fn check_name<A: Action>(namespace: &str) -> Result<(), ActionError> {
    if namespace.trim().is_empty() {
        Err(ActionError::rejected::<A>("empty namespace name"))
    } else {
        Ok(())
    }
}

/// The settings change a watch-mode choice makes: the cluster (`None`: the default) and the
/// mode (`None`: follow the default). `None` when it needs an active cluster and there is none,
/// or asks the default to follow itself.
fn watch_mode_change(
    own: bool,
    mode: Option<WatchMode>,
    active: Option<&str>,
) -> Option<(Option<String>, Option<WatchMode>)> {
    if own {
        Some((Some(active?.to_owned()), mode))
    } else {
        Some((None, Some(mode?)))
    }
}

#[cfg(test)]
mod tests {
    use flint_core::WatchMode;

    use super::watch_mode_change;
    use crate::ui::registry::{Scope, tests::assert_binds_scope};

    #[test]
    fn every_workspace_action_is_bound() {
        assert_binds_scope(Scope::Workspace, super::Workspace::bind_actions);
        assert_binds_scope(Scope::Sidebar, super::Workspace::bind_sidebar_actions);
    }

    #[test]
    fn watch_mode_choices_match_the_menu() {
        assert_eq!(
            watch_mode_change(true, Some(WatchMode::OnView), Some("kind-a")),
            Some((Some("kind-a".into()), Some(WatchMode::OnView)))
        );
        assert_eq!(
            watch_mode_change(true, None, Some("kind-a")),
            Some((Some("kind-a".into()), None))
        );
        assert_eq!(watch_mode_change(true, Some(WatchMode::All), None), None);
        assert_eq!(
            watch_mode_change(false, Some(WatchMode::All), None),
            Some((None, Some(WatchMode::All)))
        );
        assert_eq!(watch_mode_change(false, None, None), None);
    }
}

#[cfg(test)]
#[path = "workspace_tests.rs"]
mod view_tests;

#[cfg(test)]
#[path = "header_tests.rs"]
mod header_tests;

#[cfg(test)]
#[path = "shell_dialog_tests.rs"]
mod shell_dialog_tests;

#[cfg(test)]
#[path = "protect_tests.rs"]
mod protect_tests;

#[cfg(test)]
#[path = "cluster_text_tests.rs"]
mod cluster_text_tests;

#[cfg(test)]
#[path = "row_actions_tests.rs"]
mod row_actions_tests;

#[cfg(test)]
#[path = "keymap_tests.rs"]
mod keymap_tests;

#[cfg(test)]
#[path = "resource_actions_tests.rs"]
pub(super) mod resource_actions_tests;

#[cfg(test)]
#[path = "write_confirm_tests.rs"]
mod write_confirm_tests;

#[cfg(test)]
#[path = "dock_state_tests.rs"]
mod dock_state_tests;

#[cfg(test)]
#[path = "hidden_object_tests.rs"]
mod hidden_object_tests;
