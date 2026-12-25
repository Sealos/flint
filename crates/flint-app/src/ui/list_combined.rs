//! One kind across several clusters, as a virtualized table ([`flint_core::combined`]).
//!
//! A view of its own, so a single-cluster [`super::ResourceList`] is untouched. Filtering,
//! sorting and measuring run on GPUI's background executor. Every row is addressed by
//! [`RowRef`] and reported by [`CombinedRowId`], so two clusters' objects of one name stay apart.
//!
//! The workspace opens it with [`CombinedResourceList::new`] and a [`CombinedSource`], then calls
//! [`CombinedResourceList::set_source`] for each update.

// module-tests: list_combined_tests.rs

use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use flint_core::ClusterId;
use flint_core::combined::{
    CLUSTER_COLUMN, ColumnKey, CombinedCell, CombinedGroup, CombinedLine, CombinedObjects,
    CombinedQuery, CombinedRowId, CombinedSort, CombinedView, RowRef,
};
use flint_core::replicas::{Health, ReplicaFacts};
use flint_core::settings::SavedColumnWidths;
use flint_core::table::unix_now;
use gpui_kit::base::{TestSupportExt as _, TestTextExt as _};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Selectable as _, Sizable as _, StyledExt as _, Theme, h_flex,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::super::cluster_tag::tag_dot;
use super::super::detail::DetailView;
use super::super::list_combined_usage::CombinedUsage;
use super::super::list_coverage::{Gap, keeps_older_rows};
use super::super::list_model::combined::{
    self as model, CombinedSource, EmptyState, MeasuredWidths, RowSeen, TrackedRow,
};
use super::super::list_model::{self, CELL_PADDING, CHAR_WIDTH, ColumnWidths, OldRevisionColumns};
use super::super::list_usage;
use super::super::registry::{
    self, CancelSignIn, CloseDetail, EscapeFilter, FocusFilter, FocusRows, OpenSelectedRow,
    SelectFirst, SelectFromFilter, SelectLast, SelectNext, SelectPrev, ShowRowMenu,
};
use super::super::row_menu::{self, RowMenu, RowMenuHost, RowMenus};
use super::super::set_members;
use super::super::text_size::{self, at_base};
use super::super::ui_state::set_key;
use super::problems::{self, ClusterProblems, MemberFilter, ProblemFilter, ProblemListKind};
use super::{
    CONTEXT, NamespacePick, layout, limited_text, list_tooltip, long_press_area, managed, notice,
    pinned, ready_dot, ready_room, ready_tooltip, row_menu_anchor, sign_in_chip, state_chip,
    tabular_figures, unlisted_text,
};

#[path = "list_combined_members.rs"]
mod members;

use members::{Applied, Tally};

const FILTER_TOOLTIP: &str = "Filter by name, cluster, label, managed";

/// Selects a row by its cluster and uid, as clicking it does.
#[derive(Debug, Clone, Default, PartialEq, serde::Deserialize, Action)]
#[action(namespace = combined_list, no_json)]
#[serde(deny_unknown_fields)]
pub struct SelectCombinedRow {
    pub cluster: String,
    pub uid: String,
}

/// Sorts by a column, as clicking its header does.
#[derive(Debug, Clone, Default, PartialEq, serde::Deserialize, Action)]
#[action(namespace = combined_list, no_json)]
#[serde(deny_unknown_fields)]
pub struct SortCombined {
    pub key: String,
    pub occurrence: u32,
}

/// Adds a cluster to the filter or takes it out, as clicking its note does.
#[derive(Debug, Clone, Default, PartialEq, serde::Deserialize, Action)]
#[action(namespace = combined_list, no_json)]
#[serde(deny_unknown_fields)]
pub struct ToggleClusterFilter {
    pub cluster: String,
}

/// Collapses or expands a cluster's group, as clicking its header does.
#[derive(Debug, Clone, Default, PartialEq, serde::Deserialize, Action)]
#[action(namespace = combined_list, no_json)]
#[serde(deny_unknown_fields)]
pub struct ToggleClusterGroup {
    pub cluster: String,
}

/// Turns grouping by cluster on or off.
#[derive(Debug, Clone, Default, PartialEq, Action)]
#[action(namespace = combined_list, no_json)]
pub struct ToggleGroupByCluster;

/// Puts the clusters with the worst problems first while grouping by cluster, or orders them by
/// name again.
#[derive(Debug, Clone, Default, PartialEq, Action)]
#[action(namespace = combined_list, no_json)]
pub struct ToggleGroupsWorstFirst;

/// Shows or hides the `-o wide` columns.
#[derive(Debug, Clone, Default, PartialEq, Action)]
#[action(namespace = combined_list, no_json)]
pub struct ToggleCombinedWide;

/// Shows or hides old ReplicaSet revisions: a Deployment's ReplicaSets scaled to zero.
#[derive(Debug, Clone, Default, PartialEq, Action)]
#[action(namespace = combined_list, no_json)]
pub struct ToggleCombinedOldRevisions;

/// Shows only the rows with problems.
#[derive(Debug, Clone, Default, PartialEq, Action)]
#[action(namespace = combined_list, no_json)]
pub struct ToggleCombinedProblems;

/// Shows every row again after a dashboard narrowed the list to the objects it counted.
#[derive(Debug, Clone, Default, PartialEq, Action)]
#[action(namespace = combined_list, no_json)]
pub struct ShowAllCombinedRows;

/// The object a selected combined row names, in the row's own cluster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CombinedObject {
    pub cluster: String,
    pub namespace: Option<String>,
    pub name: String,
    pub uid: Box<str>,
}

/// An object to select, with its uid if already known.
#[derive(Clone)]
pub(in crate::ui) struct ObjectIdentity {
    pub cluster: String,
    pub namespace: Option<String>,
    pub name: String,
    pub uid: Option<String>,
}

/// A selection as it stood, to put back.
struct CombinedSelectionBefore {
    selected: Option<CombinedRowId>,
    line: Option<usize>,
    seen: Option<RowSeen>,
    revealed_revision: bool,
}

pub enum CombinedListEvent {
    /// A row was pressed for its menu (a right-click or a long press), just before its selection
    /// is asked for: the list hosts the menu, so it stays in front of the row's detail.
    MenuPressed,
    /// A row was selected, with its own cluster, or the selection was cleared.
    Selected(Option<CombinedRowId>),
    /// A rollout or filter change hid the selected ReplicaSet.
    OldRevisionHidden,
    /// The selected row was asked for again (Enter, or another click): show its detail.
    Reopened(CombinedRowId),
    /// The selected object was deleted from its cluster. The selection stays, so its detail
    /// stays open on the last copy, marked gone, as on a single cluster's list.
    SelectedGone(CombinedRowId),
    /// The columns' widths as last measured changed, to remember for the cluster set and kind.
    WidthsChanged {
        /// The members' contexts, as [`super::super::ui_state::set_key`] joins them.
        set: String,
        kind: flint_core::KindId,
        widths: SavedColumnWidths,
    },
}

impl EventEmitter<CombinedListEvent> for CombinedResourceList {}

pub struct CombinedResourceList {
    pub(in super::super) label: String,
    /// Which members lack this kind, or can't be confirmed to serve it.
    kind_note: Option<String>,
    /// The members that need the person: their chips say so, with a Sign In, a Cancel of one
    /// that waits for the sign-in slot, or a Retry.
    help: set_members::MemberHelp,
    latest: CombinedSource,
    /// The source being drawn and its view. Always replaced together: a [`RowRef`] means
    /// nothing in any other list.
    pub(in super::super) shown: CombinedSource,
    /// Some member row of `shown` has a NodePool, so its column is drawn.
    pub(in super::super) node_pools: bool,
    /// The rows of `view` are all of one namespace, by the list's own namespace filter.
    rows_in_one_namespace: bool,
    pub(in super::super) view: Arc<CombinedView>,
    /// The filters, and the sort asked for.
    pub(in super::super) query: CombinedQuery,
    /// What `query.objects` holds, for the notice above the rows.
    objects_label: Option<String>,
    /// Whether a problem count narrowed it to them.
    counted: bool,
    /// Moves when the narrowing or the members change: a result of an earlier one is discarded.
    filter_revision: u64,
    /// The search text left in the field when a dashboard narrowed the list. It does not apply
    /// until it is edited or the narrowing ends.
    suspended_text: Option<String>,
    /// The collapsed groups to restore when the narrowing ends.
    suspended_collapsed: Vec<String>,
    /// The sort `view` was computed with, which the header's arrow shows.
    pub(in super::super) applied_sort: Option<CombinedSort>,
    pub(in super::super) show_wide: bool,
    /// Whether old ReplicaSet revisions show, as on a single cluster's list. Hidden by default.
    pub(in super::super) show_old_revisions: bool,
    /// While grouping by cluster, the groups with the worst problems come first.
    worst_first: bool,
    /// What `view` was computed with, and what it kept of each member of `shown`.
    applied: Applied,
    /// The selected row is being scrolled into view: until the next frame, where it was drawn
    /// says nothing.
    revealing: bool,
    /// How many old revisions the drawn view hides.
    old_revisions_hidden: usize,
    /// Keep a revision opened by name or being edited until the selection moves.
    revealed_revision: bool,
    revision_detail: Option<WeakEntity<DetailView>>,
    /// The selected row is gone from its cluster: its pane stays open, marked gone.
    selected_gone: bool,
    pub(in super::super) problems: ProblemFilter,
    widths: ColumnWidths,
    /// The most a row's markers took beside its name, in characters, while these columns are
    /// shown.
    marker_chars: usize,
    /// What the drawn rows say of their problems, if they do ([`Self::find_why`]).
    why: Option<MemberFilter>,
    /// The widths last saved or reported to be: the newest measurement, not the grown ones.
    saved_widths: SavedColumnWidths,
    pub(in super::super) selected: Option<CombinedRowId>,
    selected_line: Option<usize>,
    /// Where the selected row was last listed, to tell it gone from no longer covered.
    selected_seen: Option<RowSeen>,
    /// The selection the last change replaced, for [`Self::undo_selection`].
    selection_before: Option<CombinedSelectionBefore>,
    /// Whether `view` is a finished computation, not the empty one the list opens with.
    view_ready: bool,
    /// Down in the filter while rows were computing: select the first row once they land.
    select_first_in: Option<AnyWindowHandle>,
    pending_object: Option<(ObjectIdentity, AnyWindowHandle)>,
    /// The widths of the newest list and namespace scope.
    measured: Option<MeasuredWidths>,
    computing: bool,
    dirty: bool,
    /// Whether the list is where the person can see it. While another view covers it, nothing
    /// is filtered or sorted: a change only marks the list as changed ([`Self::stale`]).
    visible: bool,
    waits: super::Waits,
    /// Whether the ages were drawn since they last counted on.
    drawn_since_tick: bool,
    /// How many redraws were asked for so that ages count on.
    #[cfg(test)]
    age_ticks: usize,
    /// The list changed while it was covered, or something under it did: `shown` and `view` are
    /// not trusted until a result lands that was built after the list was shown again, from a
    /// source that includes what changed meanwhile. Only a covered list is made stale; a shown
    /// list that is not stale stays usable through every ordinary update.
    ///
    /// Why it ends, whatever keeps changing: only work that started before the list was shown
    /// again does not count (a merge already running, a computation already running, one
    /// started before it was covered again), and what changes after that moment is an ordinary
    /// update, as for a list shown all along. So at most the work in flight, one merge
    /// ([`Self::source_owed`]) and one computation lie between showing the list and its being
    /// current. A revocation or query change in that time discards the computation it
    /// reaches ([`Self::forget_usage`]) and the next one counts.
    stale: bool,
    /// A merge of the members is still owed: the changes that came while covered are not in
    /// `latest`. Only a source collected after the list was shown again ends it.
    source_owed: bool,
    /// Moves each time the list is covered or shown, so work started in an earlier span of
    /// either does not count.
    shown_epoch: u64,
    /// `shown_epoch` as the computation now running started, and whether its source was not
    /// owed a newer merge.
    computing_epoch: u64,
    computing_counts: bool,
    /// How many filter-and-sort jobs were started, for tests of what a covered list costs.
    #[cfg(test)]
    computes: usize,
    remeasure: bool,
    pub(in super::super) drawn: Vec<(usize, f32)>,
    /// Which of them stay in view when the table is scrolled sideways, worked out once a frame.
    pins: layout::Pins,
    width_probe: super::WidthProbe,
    /// The pane width this frame was laid out for, at the default text size.
    laid_out_width: Option<f32>,
    /// How much bigger than the default the text was last drawn ([`text_size::zoom`]).
    zoom: f32,
    scroll: UniformListScrollHandle,
    hscroll: ScrollHandle,
    focus: FocusHandle,
    filter: Entity<InputState>,
    /// A row's context menu, and the one now open, on its row's cluster and uid.
    row_menus: RowMenus<CombinedRowId>,
    _compute: Task<()>,
    _tick: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl CombinedResourceList {
    /// A combined list titled `label`. Build `source` with [`CombinedSource::new`].
    pub fn new(
        label: String,
        source: CombinedSource,
        namespaces: Vec<String>,
        saved_widths: SavedColumnWidths,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let filter =
            cx.new(|cx| InputState::new(window, cx).placeholder(super::FILTER_PLACEHOLDER));
        let on_filter = cx.subscribe_in(&filter, window, |this, input, event, _, cx| {
            if let InputEvent::Change = event {
                this.suspended_text = None;
                this.query.text = input.read(cx).value().to_string();
                this.recompute(cx);
            }
        });
        // Ages keep counting while the window is in front.
        let tick = cx.spawn_in(window, async move |this, cx| {
            let covered = |list: &mut Self| (!list.visible).then(|| list.waits.add());
            while super::wait_while(&this, cx, covered).await {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let alive = this.update_in(cx, |list, window, cx| {
                    if std::mem::take(&mut list.drawn_since_tick)
                        && window.is_window_active()
                        && list.visible
                        && list.view.line_count() > 0
                        && list_model::has_ticking_columns(&list.shown.columns)
                    {
                        #[cfg(test)]
                        {
                            list.age_ticks += 1;
                        }
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        });
        let columns = source.columns.clone();
        let mut list = Self {
            label,
            kind_note: None,
            help: Default::default(),
            node_pools: source.fills_node_pools(),
            shown: source.clone(),
            latest: source,
            rows_in_one_namespace: false,
            view: Arc::new(CombinedView::default()),
            query: CombinedQuery {
                namespaces,
                ..CombinedQuery::default()
            },
            objects_label: None,
            counted: false,
            filter_revision: 0,
            suspended_text: None,
            suspended_collapsed: Vec::new(),
            applied_sort: None,
            show_wide: false,
            show_old_revisions: false,
            worst_first: false,
            applied: Applied::default(),
            revealing: false,
            old_revisions_hidden: 0,
            revealed_revision: false,
            revision_detail: None,
            selected_gone: false,
            problems: ProblemFilter::default(),
            marker_chars: 0,
            why: None,
            widths: ColumnWidths::seeded(saved_widths.clone(), &columns),
            saved_widths,
            selected: None,
            selected_line: None,
            selected_seen: None,
            selection_before: None,
            view_ready: false,
            select_first_in: None,
            pending_object: None,
            measured: None,
            computing: false,
            dirty: false,
            visible: true,
            waits: super::Waits::default(),
            drawn_since_tick: false,
            #[cfg(test)]
            age_ticks: 0,
            stale: false,
            source_owed: false,
            shown_epoch: 0,
            computing_epoch: 0,
            computing_counts: false,
            #[cfg(test)]
            computes: 0,
            remeasure: false,
            drawn: Vec::new(),
            pins: layout::Pins::default(),
            width_probe: super::WidthProbe::default(),
            laid_out_width: None,
            zoom: 1.,
            scroll: UniformListScrollHandle::new(),
            hscroll: ScrollHandle::new(),
            focus: cx.focus_handle(),
            filter,
            row_menus: RowMenus::default(),
            _compute: Task::ready(()),
            _tick: tick,
            _subscriptions: vec![on_filter],
        };
        list.recompute(cx);
        list
    }

    pub fn focus_handle(&self) -> &FocusHandle {
        &self.focus
    }

    /// The selected row, with the cluster it belongs to.
    pub fn selected(&self) -> Option<&CombinedRowId> {
        self.selected.as_ref()
    }

    /// The handlers only this list has. The workspace forwards them, so they work wherever
    /// focus is in the window.
    pub fn bind_actions<B: registry::Bind<Self>>(bind: B) -> B {
        bind.bind::<SelectCombinedRow>(Self::on_select_row)
            .bind::<SortCombined>(Self::on_sort)
            .bind::<ToggleClusterFilter>(Self::on_filter_cluster)
            .bind::<ToggleClusterGroup>(Self::on_toggle_group)
            .bind::<ToggleGroupByCluster>(Self::on_group_by)
            .bind::<ToggleGroupsWorstFirst>(Self::on_worst_first)
            .bind::<ToggleCombinedWide>(Self::on_wide)
            .bind::<ToggleCombinedOldRevisions>(Self::on_old_revisions)
            .bind::<ToggleCombinedProblems>(Self::on_problems)
            .bind::<ShowAllCombinedRows>(Self::on_show_all)
    }

    /// The list actions it shares with a single-cluster list, forwarded the same way.
    pub fn bind_list_actions<B: registry::Bind<Self>>(bind: B) -> B {
        bind.bind::<SelectPrev>(Self::on_prev)
            .bind::<SelectNext>(Self::on_next)
            .bind::<SelectFirst>(Self::on_first)
            .bind::<SelectLast>(Self::on_last)
            .bind::<CloseDetail>(Self::on_close)
            .bind::<OpenSelectedRow>(Self::on_open_selected)
            .bind::<FocusFilter>(Self::on_focus_filter)
            .bind::<ShowRowMenu>(Self::show_selected_row_menu)
    }

    /// Gives each row a context menu built by `menu`; right-clicking a row selects it first.
    pub fn set_row_menu(&mut self, menu: RowMenu) {
        self.row_menus.set_builder(menu);
    }

    /// Whether the selected row is listed and rows have a menu: what [`ShowRowMenu`] needs.
    pub(in crate::ui) fn can_show_row_menu(&self) -> bool {
        !self.out_of_date()
            && self.row_menus.has_builder()
            && self
                .selected
                .as_ref()
                .is_some_and(|id| self.is_listed_row(id))
    }

    /// Whether the row of object `uid` on `cluster` is the selected one, among those listed.
    pub(in crate::ui) fn lists_selected(&self, cluster: &str, uid: &str) -> bool {
        !self.out_of_date()
            && self.selected_line.is_some()
            && self.selected.as_ref().is_some_and(|id| {
                *id.cluster == *cluster && *id.uid == *uid && !self.problems_hide(id)
            })
    }

    /// Whether a row's context menu is open on this list.
    pub(in crate::ui) fn has_open_row_menu(&self) -> bool {
        self.row_menus.is_open()
    }

    /// The row the open menu is on, by its cluster and uid.
    #[cfg(test)]
    pub(in crate::ui) fn open_row_menu(&self) -> Option<&CombinedRowId> {
        self.row_menus.open_row()
    }

    /// Shift-F10 or the Menu key, or Show Row Menu from the palette: the selected row's menu, as
    /// a right-click opens it. A dialog keeps the keys.
    pub(in crate::ui) fn show_selected_row_menu(
        &mut self,
        _: &ShowRowMenu,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if gpui_kit::component::WindowExt::has_active_dialog(window, cx) {
            cx.propagate();
            return;
        }
        if self.out_of_date() {
            return;
        }
        let Some(id) = self.selected.clone().filter(|id| !self.problems_hide(id)) else {
            return;
        };
        let Some(line) = model::line_of(&self.shown.list, &self.view, &id) else {
            return;
        };
        let rows = self.scroll.0.borrow().base_handle.clone();
        let position = row_menu_anchor(
            self.hscroll.bounds(),
            rows.bounds(),
            rows.offset().y,
            line,
            px(self.row_height() * self.zoom),
        );
        row_menu::show_row_menu(self, id, position, window, cx);
    }

    /// The filter field's focus.
    #[cfg(test)]
    pub(in super::super) fn filter_handle(&self, cx: &App) -> FocusHandle {
        self.filter.focus_handle(cx)
    }

    /// The selected row's object, while the row is listed.
    pub fn selected_object(&self) -> Option<CombinedObject> {
        if self.out_of_date() {
            return None;
        }
        let id = self.selected.as_ref()?;
        let line = model::line_of(&self.shown.list, &self.view, id)?;
        let Some(CombinedLine::Row(at)) = self.view.line(line) else {
            return None;
        };
        let info = self.shown.list.row_info(at)?;
        Some(CombinedObject {
            cluster: id.cluster.to_string(),
            namespace: info.namespace.map(str::to_owned),
            name: info.name.to_owned(),
            uid: info.uid.into(),
        })
    }

    /// Clears the selection, as Esc does.
    pub fn clear_selection(&mut self, cx: &mut Context<Self>) {
        self.pending_object = None;
        let before = self.selection_now();
        self.selected_line = None;
        self.selected_seen = None;
        self.selected_gone = false;
        if self.selected.take().is_some() {
            self.selection_before = Some(before);
            self.revealed_revision = false;
            self.selection_moved(cx);
            cx.emit(CombinedListEvent::Selected(None));
            cx.notify();
        }
    }

    pub(in crate::ui) fn track_revision_detail(&mut self, detail: &Entity<DetailView>) {
        self.revision_detail = Some(detail.downgrade());
    }

    fn hides_revision(&self, source: &CombinedSource, id: &CombinedRowId) -> bool {
        if self.show_old_revisions
            || self.query.objects.is_some()
            || source
                .kind
                .as_ref()
                .is_none_or(|kind| kind.as_str() != list_model::OLD_REVISION_KIND)
        {
            return false;
        }
        let Some((index, member)) = source
            .list
            .members()
            .iter()
            .enumerate()
            .find(|(_, member)| member.cluster() == &*id.cluster)
        else {
            return false;
        };
        let snapshot = member.snapshot();
        let Some(row) = source.list.find_row(index, &id.uid) else {
            return false;
        };
        let text = self.query.text.trim();
        OldRevisionColumns::for_list(snapshot.kind.as_str(), &snapshot.columns)
            .is_some_and(|columns| columns.is_old(row))
            && (text.is_empty()
                || (!member
                    .display_name()
                    .to_ascii_lowercase()
                    .contains(&text.to_ascii_lowercase())
                    && !flint_core::view::text_filter(snapshot, text, unix_now())(row)))
    }

    /// The job kept the selection provisionally. Check the live edit before publishing it.
    fn reconcile_revision_selection(
        &mut self,
        source: &CombinedSource,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(id) = self
            .selected
            .as_ref()
            .filter(|id| !self.revealed_revision && self.hides_revision(source, id))
        else {
            return false;
        };
        if self
            .revision_detail
            .as_ref()
            .and_then(WeakEntity::upgrade)
            .is_some_and(|detail| {
                let detail = detail.read(cx);
                let object = detail.object();
                object.cluster.as_str() == &*id.cluster
                    && *object.uid == *id.uid
                    && detail.has_unapplied_edit(cx)
            })
        {
            self.revealed_revision = true;
            return false;
        }
        self.selected = None;
        self.selected_line = None;
        self.selected_seen = None;
        self.selected_gone = false;
        self.selection_before = None;
        cx.emit(CombinedListEvent::OldRevisionHidden);
        true
    }

    /// The old-revision filter keeps the selected row: once the selection moves, an old
    /// revision it kept is hidden again.
    fn selection_moved(&mut self, cx: &mut Context<Self>) {
        let hides_old = !self.show_old_revisions
            && self
                .latest
                .kind
                .as_ref()
                .is_some_and(|kind| kind.as_str() == list_model::OLD_REVISION_KIND);
        if hides_old {
            self.recompute(cx);
        }
    }

    /// Selects the object when a view containing it is installed.
    pub(in crate::ui) fn select_object(
        &mut self,
        identity: ObjectIdentity,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_first_in = None;
        self.pending_object = Some((identity, window.window_handle()));
        if self.view_ready && !self.computing && !self.out_of_date() {
            self.select_pending_object(window, cx);
        }
    }

    fn select_pending_object(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // It waits for the rows of a list that was covered: a computation lands when it is shown.
        if self.out_of_date() {
            return;
        }
        let Some((target, _)) = &self.pending_object else {
            return;
        };
        // The person moved on to the filter while the row loaded: leave their typing alone.
        if self.filter.focus_handle(cx).contains_focused(window, cx) {
            self.pending_object = None;
            return;
        }
        let list = &self.shown.list;
        let line = if let Some(uid) = &target.uid {
            let id = CombinedRowId {
                cluster: target.cluster.as_str().into(),
                uid: uid.as_str().into(),
            };
            model::line_of(list, &self.view, &id)
        } else {
            (0..self.view.line_count()).find(|&line| {
                matches!(self.view.line(line), Some(CombinedLine::Row(at))
                if list.members()[at.member()].cluster() == target.cluster
                    && list.row_info(at).is_some_and(|row| {
                        row.namespace == target.namespace.as_deref() && row.name == target.name
                    }))
            })
        };
        if let Some(line) = line {
            self.select_line(line, window, cx);
        }
    }

    fn selection_now(&self) -> CombinedSelectionBefore {
        CombinedSelectionBefore {
            selected: self.selected.clone(),
            line: self.selected_line,
            seen: self.selected_seen.clone(),
            revealed_revision: self.revealed_revision,
        }
    }

    /// Puts back the selection the last change replaced, saying nothing: whether there was one.
    /// A row that left the list has none to go back to.
    pub(in crate::ui) fn undo_selection(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(before) = self.selection_before.take() else {
            return false;
        };
        self.selected = before.selected;
        self.selected_line = before.line;
        self.selected_seen = before.seen;
        self.revealed_revision = before.revealed_revision;
        self.selection_moved(cx);
        self.selected_gone = false;
        cx.notify();
        true
    }

    /// Selects `wanted` again, as asked for before a question about leaving the row shown.
    pub(in crate::ui) fn reselect(
        &mut self,
        wanted: &CombinedRowId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.out_of_date() {
            // A chosen row is not dropped: it is selected once the rows have landed.
            self.pending_object = Some((
                ObjectIdentity {
                    cluster: wanted.cluster.to_string(),
                    namespace: None,
                    name: String::new(),
                    uid: Some(wanted.uid.to_string()),
                },
                window.window_handle(),
            ));
            return;
        }
        if let Some(line) = model::line_of(&self.shown.list, &self.view, wanted) {
            self.select_line(line, window, cx);
        }
    }

    /// What the newest source drew its usage from, for the next one to reuse.
    pub(in crate::ui) fn latest_usage(&self) -> Arc<CombinedUsage> {
        self.latest.usage.clone()
    }

    /// Revoke the readings immediately, including a view calculation still in flight.
    pub(in crate::ui) fn forget_usage(&mut self, cluster: &str, cx: &mut Context<Self>) {
        Arc::make_mut(&mut self.latest.usage).forget(cluster);
        Arc::make_mut(&mut self.shown.usage).forget(cluster);
        self.filter_revision += 1;
        // The order and the filters of the view may have used what was taken away.
        if !self.visible {
            self.note_change();
        }
        cx.notify();
    }

    /// Whether the list is shown to the person.
    pub(in crate::ui) fn is_shown(&self) -> bool {
        self.visible
    }

    /// Sets whether another view covers the list. Covered, it computes nothing; shown again, it
    /// computes once, over the newest rows, if anything changed meanwhile. `source_follows`: a
    /// newer source is on its way ([`Self::set_source_collected`] computes), so the old one is
    /// not. Either way, work started before this call no longer counts.
    pub(in crate::ui) fn set_shown(
        &mut self,
        shown: bool,
        source_follows: bool,
        cx: &mut Context<Self>,
    ) {
        if self.visible == shown {
            return;
        }
        self.visible = shown;
        if shown {
            self.waits.end();
        }
        self.shown_epoch += 1;
        if shown && source_follows {
            self.stale = true;
            self.source_owed = true;
        }
        if shown && self.stale && !self.source_owed {
            self.recompute(cx);
        }
    }

    /// The span of being shown or covered the list is in, for a merge to say when it collected
    /// its members ([`Self::set_source_collected`]).
    pub(in crate::ui) fn shown_epoch(&self) -> u64 {
        self.shown_epoch
    }

    /// Whether the list is out of date ([`Self::out_of_date`]): it shows no row as current.
    pub(in crate::ui) fn is_out_of_date(&self) -> bool {
        self.stale
    }

    /// Notes that the rows the list would show changed while it was covered, and that a merge
    /// of the members is owed.
    pub(in crate::ui) fn mark_stale(&mut self) {
        if !self.visible {
            self.note_change();
            self.source_owed = true;
        }
    }

    /// Whether a merge of the members is owed: the only record of it, cleared by a merge that
    /// counted ([`Self::set_source_collected`]).
    pub(in crate::ui) fn is_source_owed(&self) -> bool {
        self.source_owed
    }

    /// Notes that a merge is owed without saying the rows changed, as when one failed.
    pub(in crate::ui) fn owe_source(&mut self) {
        self.source_owed = true;
    }

    /// Records a change `shown` and `view` do not include, for a list that was covered.
    fn note_change(&mut self) {
        self.stale = true;
    }

    /// Whether `shown` and `view` are older than what the list was given, because it was covered
    /// while that changed and no result built since it was shown again has landed. Nothing reads
    /// a row or acts on one then, and the list says it is loading. A list shown all along is
    /// never out of date, as it computes at once.
    pub(super) fn out_of_date(&self) -> bool {
        self.stale
    }

    /// How many filter-and-sort jobs were started since the list was made.
    #[cfg(test)]
    pub(in crate::ui) fn computes(&self) -> usize {
        self.computes
    }

    /// Replaces what the list shows. Filters on clusters that left the list are dropped.
    pub fn set_source(&mut self, source: CombinedSource, cx: &mut Context<Self>) {
        // Built now, so after the list was shown again if it is shown.
        self.replace_source(source, self.visible, cx);
    }

    /// [`Self::set_source`] for a merge whose members were collected in span `epoch`
    /// ([`Self::shown_epoch`]). Whether it counts: one collected before the list was last
    /// covered or shown lacks what changed since, so a merge stays owed.
    pub(in crate::ui) fn set_source_collected(
        &mut self,
        source: CombinedSource,
        epoch: u64,
        cx: &mut Context<Self>,
    ) -> bool {
        let counts = self.visible && epoch == self.shown_epoch;
        self.replace_source(source, counts, cx);
        counts
    }

    fn replace_source(&mut self, source: CombinedSource, ends_debt: bool, cx: &mut Context<Self>) {
        let known = |id: &String| source.list.members().iter().any(|m| m.cluster() == id);
        self.query.clusters.retain(known);
        self.query.collapsed.retain(known);
        self.suspended_collapsed.retain(known);
        let same_members = self
            .latest
            .list
            .members()
            .iter()
            .map(|m| m.cluster())
            .eq(source.list.members().iter().map(|m| m.cluster()));
        if self.query.objects.is_some() && !same_members {
            self.filter_revision += 1;
        }
        self.latest = source;
        if ends_debt {
            self.source_owed = false;
        }
        self.recompute(cx);
    }

    /// Shows another kind in this list, titled `label`, keeping what the person set up: the text
    /// filter, the cluster chips, the grouping and the sort, which applies once the new kind
    /// has its column.
    /// What belongs to the old kind goes: its selection, its dashboard narrowing and its note.
    pub fn switch_kind(
        &mut self,
        label: String,
        source: CombinedSource,
        saved_widths: SavedColumnWidths,
        cx: &mut Context<Self>,
    ) {
        self.end_objects();
        self.label = label;
        self.kind_note = None;
        self.hide_rows(cx);
        // The new kind's columns start from the widths it was saved with, not from the old one's.
        self.widths = ColumnWidths::seeded(saved_widths.clone(), &source.columns);
        self.saved_widths = saved_widths;
        self.set_source(source, cx);
        cx.notify();
    }

    /// The namespaces the list is narrowed to. Empty means all.
    pub fn namespaces(&self) -> &[String] {
        &self.query.namespaces
    }

    pub fn set_namespaces(&mut self, namespaces: Vec<String>, cx: &mut Context<Self>) {
        // Choosing namespaces asks for those, so a narrowing to chosen objects ends, even
        // when the choice is the one already made.
        let narrowed = self.end_objects();
        if narrowed || self.query.namespaces != namespaces {
            self.query.namespaces = namespaces;
            self.remeasure = true;
            self.recompute(cx);
            cx.notify();
        }
    }

    pub fn set_group_by_cluster(&mut self, grouped: bool, cx: &mut Context<Self>) {
        if self.query.group_by_cluster != grouped {
            self.query.group_by_cluster = grouped;
            self.recompute(cx);
        }
    }

    /// Whether `cluster` is still a member. Its chip or header can outlive it until the next
    /// view is drawn, and a filter on it would match nothing with no chip left to clear it.
    fn is_member(&self, cluster: &str) -> bool {
        self.latest
            .list
            .members()
            .iter()
            .any(|m| m.cluster() == cluster)
    }

    /// Narrows the list to `objects`, called `label` in its notice, in every namespace.
    pub fn show_objects(
        &mut self,
        label: String,
        objects: Arc<CombinedObjects>,
        cx: &mut Context<Self>,
    ) {
        // A search or a collapsed group must not hide what was counted.
        if self.query.objects.is_none() {
            self.suspended_collapsed = std::mem::take(&mut self.query.collapsed);
        } else {
            self.query.collapsed.clear();
        }
        self.suspended_text = Some(self.query.text.clone());
        self.objects_label = Some(label);
        self.counted = false;
        // The row already shown stays selected when it is one of them: leaving it would ask
        // about an edit of it that is not being left.
        let keeps = self.selected_in(&objects);
        self.query.objects = Some(objects);
        self.query.clusters.clear();
        if keeps {
            self.filter_revision += 1;
            self.view = Arc::new(CombinedView::default());
            self.view_ready = false;
        } else {
            self.hide_rows(cx);
        }
        self.remeasure = true;
        self.recompute(cx);
        cx.notify();
    }

    /// [`Self::show_objects`] for the objects a problem count counted: each row says why.
    pub fn show_counted(
        &mut self,
        label: String,
        objects: Arc<CombinedObjects>,
        cx: &mut Context<Self>,
    ) {
        self.show_objects(label, objects, cx);
        self.counted = true;
    }

    /// Whether the selected row is one of `objects`.
    fn selected_in(&self, objects: &CombinedObjects) -> bool {
        let Some(id) = &self.selected else {
            return false;
        };
        let list = &self.shown.list;
        list.members()
            .iter()
            .position(|m| *m.cluster() == *id.cluster)
            .and_then(|member| list.find_row(member, &id.uid))
            .is_some_and(|row| {
                objects.holds(&id.cluster, row.namespace.as_deref(), &row.name, &id.uid)
            })
    }

    /// Shows only `cluster`'s rows, and every object of them.
    pub fn show_cluster(&mut self, cluster: &str, cx: &mut Context<Self>) {
        if self.is_member(cluster) {
            self.end_objects();
            self.query.clusters = vec![cluster.to_owned()];
            self.hide_rows(cx);
            self.remeasure = true;
            self.recompute(cx);
            cx.notify();
        }
    }

    /// Until the new narrowing's rows land, none of the earlier ones can be seen or selected.
    fn hide_rows(&mut self, cx: &mut Context<Self>) {
        self.filter_revision += 1;
        self.clear_selection(cx);
        self.view = Arc::new(CombinedView::default());
        self.view_ready = false;
    }

    /// Ends a dashboard's narrowing and restores what it suspended. Whether there was one.
    fn end_objects(&mut self) -> bool {
        self.pending_object = None;
        if self.query.objects.take().is_none() {
            return false;
        }
        self.objects_label = None;
        self.counted = false;
        self.suspended_text = None;
        self.query.collapsed = std::mem::take(&mut self.suspended_collapsed);
        self.filter_revision += 1;
        true
    }

    /// What a dashboard narrowed the list to, if anything.
    pub fn objects_label(&self) -> Option<&str> {
        self.objects_label.as_deref()
    }

    fn on_show_all(&mut self, _: &ShowAllCombinedRows, _: &mut Window, cx: &mut Context<Self>) {
        self.show_all(cx);
    }

    /// Ends a narrowing to chosen objects, if there is one.
    pub fn show_all(&mut self, cx: &mut Context<Self>) {
        if self.end_objects() {
            self.remeasure = true;
            self.recompute(cx);
            cx.notify();
        }
    }

    pub fn toggle_cluster_filter(&mut self, cluster: &str, cx: &mut Context<Self>) {
        if !self.is_member(cluster) {
            return;
        }
        let members = self.latest.list.members().len();
        model::toggle_cluster(&mut self.query.clusters, cluster, members);
        self.recompute(cx);
    }

    pub fn toggle_group(&mut self, cluster: &str, cx: &mut Context<Self>) {
        if !self.is_member(cluster) {
            return;
        }
        let collapsed = &mut self.query.collapsed;
        match collapsed.iter().position(|c| c == cluster) {
            Some(at) => {
                collapsed.remove(at);
            }
            None => collapsed.push(cluster.to_owned()),
        }
        self.recompute(cx);
    }

    /// Cycles the sort for `column`, starting descending for numeric columns.
    pub fn toggle_sort(&mut self, column: &ColumnKey, cx: &mut Context<Self>) {
        let Some(at) = self.latest.list.column_index(column) else {
            return;
        };
        if self.latest.masked[at] {
            return;
        }
        let numeric = list_model::is_numeric(&self.latest.columns[at]);
        self.query.sort = model::next_sort(self.query.sort.as_ref(), column, numeric);
        self.recompute(cx);
    }

    /// Starts a filter-and-sort over the newest source, unless one is running; then it runs
    /// again when that one ends, so bursts of changes coalesce.
    fn recompute(&mut self, cx: &mut Context<Self>) {
        // A covered list only notes that it changed: it computes once when it is shown again.
        if !self.visible {
            self.note_change();
            return;
        }
        if self.computing {
            self.dirty = true;
            return;
        }
        self.computing = true;
        self.dirty = false;
        self.computing_epoch = self.shown_epoch;
        self.computing_counts = !self.source_owed;
        #[cfg(test)]
        {
            self.computes += 1;
        }
        let source = self.latest.clone();
        let sort = model::effective_sort(&source, self.query.sort.as_ref(), self.show_wide);
        let mut query = CombinedQuery {
            sort: sort.as_ref().and_then(|sort| {
                let column = source.list.column_index(&sort.column)?;
                Some(CombinedSort {
                    column: sort.column.clone(),
                    descending: list_model::descending_for_cells(
                        &source.columns[column],
                        sort.descending,
                    ),
                })
            }),
            group_order: self.group_order(&source),
            ..self.query.clone()
        };
        // A count covers every namespace, whatever the picker holds.
        if query.objects.is_some() {
            query.namespaces.clear();
            if self.suspended_text.as_ref() == Some(&query.text) {
                query.text.clear();
            }
        }
        let selected = self.selected.clone();
        let seen = self.selected_seen.clone();
        let cached = self.measured.clone();
        let restart = std::mem::take(&mut self.remeasure);
        let revision = self.filter_revision;
        let job_source = source.clone();
        let keep = self.problem_keep(&source);
        // As on a single cluster: a search shows them, and so does a narrowing to named objects.
        let hide_old =
            !self.show_old_revisions && query.text.trim().is_empty() && query.objects.is_none();
        // An object asked for by name is shown even if it is an old revision.
        let pending = self
            .pending_object
            .as_ref()
            .map(|(target, _)| target.clone());
        let job = cx.background_spawn(async move {
            compute_view(
                &job_source,
                &query,
                keep.as_ref(),
                hide_old.then_some(pending.as_ref()),
                selected,
                seen,
                cached,
                unix_now(),
            )
        });
        self._compute = cx.spawn(async move |this, cx| {
            let computed = job.await;
            let select_in = this.update(cx, |list, cx| {
                list.install_at(revision, computed, source, sort, restart, cx)
            });
            if let Ok(Some(window)) = select_in {
                let _ = window.update(cx, |_, window, cx| {
                    let _ = this.update(cx, |list, cx| {
                        if list.pending_object.is_some() {
                            list.select_pending_object(window, cx);
                        } else if list.focus.is_focused(window) {
                            list.select_first_if_none(window, cx);
                        }
                    });
                });
            }
        });
    }

    /// Publishes a computation started at filter `revision`.
    fn install_at(
        &mut self,
        revision: u64,
        computed: Computed,
        source: CombinedSource,
        sort: Option<CombinedSort>,
        restart: bool,
        cx: &mut Context<Self>,
    ) -> Option<AnyWindowHandle> {
        if revision != self.filter_revision {
            self.computing = false;
            self.remeasure |= restart;
            self.recompute(cx);
            return None;
        }
        self.install(computed, source, sort, restart, cx)
    }

    /// Reports the newest measurement to be remembered, when rows were measured and it differs
    /// from the last one.
    fn remember_widths(
        &mut self,
        source: &CombinedSource,
        measured: &MeasuredWidths,
        cx: &mut Context<Self>,
    ) {
        let Some(kind) = source.kind.clone() else {
            return;
        };
        if measured.rows == 0 {
            return;
        }
        let mut now = ColumnWidths::to_saved(&source.columns, &measured.widths);
        // Keep the measurements from the last poll across an opening without a feed.
        for column in flint_core::table::usage_columns() {
            let key = column.key();
            if let Some(&saved) = self.saved_widths.get(&key) {
                now.entry(key).or_insert(saved);
            }
        }
        if now != self.saved_widths {
            self.saved_widths = now.clone();
            let set = set_key(source.list.members().iter().map(|m| m.cluster()));
            cx.emit(CombinedListEvent::WidthsChanged {
                set,
                kind,
                widths: now,
            });
        }
    }

    /// Publishes a finished computation: the source, its view and the selection's line
    /// together, so a key never steps from a line of another view. Returns the window to
    /// complete a pending selection in, once no further computation is due.
    fn install(
        &mut self,
        computed: Computed,
        source: CombinedSource,
        sort: Option<CombinedSort>,
        restart: bool,
        cx: &mut Context<Self>,
    ) -> Option<AnyWindowHandle> {
        self.reconcile_problem_selection(cx);
        self.computing = false;
        if self.selected == computed.selected && self.reconcile_revision_selection(&source, cx) {
            self.remeasure |= restart;
            self.recompute(cx);
            return None;
        }
        let first_install = !std::mem::replace(&mut self.view_ready, true);
        let groups_before = self.group_clusters();
        let was_in_view = self.selected_in_view();
        self.widths
            .update(&source.columns, &computed.measured.widths, restart);
        self.marker_chars = if restart {
            computed.measured.marker_chars
        } else {
            self.marker_chars.max(computed.measured.marker_chars)
        };
        self.remember_widths(&source, &computed.measured, cx);
        self.measured = Some(computed.measured);
        self.node_pools = source.fills_node_pools();
        self.shown = source;
        self.view = Arc::new(computed.view);
        self.rows_in_one_namespace = computed.one_namespace;
        // Current if it started after the list was shown again, over a source that was not owed
        // a newer merge. What changed since is an ordinary update.
        if self.computing_epoch == self.shown_epoch && self.computing_counts {
            self.stale = false;
        }
        let sort_changed = self.applied_sort != sort;
        self.applied_sort = sort;
        self.drawn = self.layout(self.laid_out_width);
        self.problems.set_awaiting(computed.awaiting);
        self.old_revisions_hidden = computed.old_revisions_hidden;
        self.applied = computed.applied;
        if self.selected == computed.selected {
            let tracked = computed.tracked.unwrap_or(TrackedRow {
                line: None,
                seen: None,
                gone: false,
            });
            self.selected_line = tracked.line;
            self.selected_seen = tracked.seen;
            let member_left = self.selected.as_ref().is_some_and(|id| {
                !self
                    .shown
                    .list
                    .members()
                    .iter()
                    .any(|m| m.cluster() == &*id.cluster)
            });
            if tracked.gone && !member_left {
                // Deleted: its pane stays on the last copy, marked gone.
                if let Some(id) = self.selected.clone()
                    && !std::mem::replace(&mut self.selected_gone, true)
                {
                    cx.emit(CombinedListEvent::SelectedGone(id));
                }
            } else if tracked.gone {
                // Its cluster left the set: nothing of it is shown any more.
                self.selection_before = None;
                self.selected = None;
                self.selected_line = None;
                self.selected_seen = None;
                cx.emit(CombinedListEvent::Selected(None));
            }
        } else {
            // Chosen while this ran, on the view before it.
            self.selected_line = self
                .selected
                .as_ref()
                .and_then(|id| model::line_of(&self.shown.list, &self.view, id));
            self.dirty = true;
        }
        if sort_changed
            && !first_install
            && let Some(line) = self.selected_line
        {
            self.scroll.scroll_to_item(line, ScrollStrategy::Center);
        } else if let Some(line) = self.selected_line
            && was_in_view
            && (self.revealing || groups_before != self.group_clusters())
        {
            // Groups that change places must not take the selected row out of sight: the keys
            // act from it.
            self.scroll.scroll_to_item(line, ScrollStrategy::Nearest);
            self.revealing = true;
        }
        cx.notify();
        if self.dirty {
            self.recompute(cx);
        }
        if self.computing {
            None
        } else {
            self.pending_object
                .as_ref()
                .map(|(_, window)| *window)
                .or(self.select_first_in.take())
        }
    }

    /// The clusters of the groups drawn, in order.
    fn group_clusters(&self) -> Vec<String> {
        let members = self.shown.list.members();
        let groups = self.view.groups().iter();
        groups
            .map(|group| members[group.member].cluster().to_owned())
            .collect()
    }

    /// Whether the selected row is among those on screen, or about to be.
    fn selected_in_view(&self) -> bool {
        let Some(line) = self.selected_line else {
            return false;
        };
        let rows = self.scroll.0.borrow().base_handle.clone();
        let height = px(self.row_height() * self.zoom);
        let top = height * line as f32 + rows.offset().y;
        self.revealing || (top + height > px(0.) && top < rows.bounds().size.height)
    }

    /// What the rows say of their problems, each on a line of its own: with Problems on, or when
    /// a problem count opened the list. It depends on nothing that changes by itself, so that no
    /// row moves under the pointer when a problem comes or goes.
    fn find_why(&self) -> Option<MemberFilter> {
        if self.counted {
            let members = self.shown.list.members().iter().map(|m| m.cluster());
            return self
                .problems
                .members_known(self.shown.kind.as_ref(), members);
        }
        self.applied.keep.clone()
    }

    fn row_height(&self) -> f32 {
        problems::row_height(self.why.is_some())
    }

    /// Why the selected row is shown, in full, when the rows say it.
    fn selected_reason(&self, theme: &Theme) -> Option<AnyElement> {
        let why = self.why.as_ref()?;
        let Some(CombinedLine::Row(at)) = self.view.line(self.selected_line?) else {
            return None;
        };
        let member = &self.shown.list.members()[at.member()];
        let row = member.snapshot().rows.get(at.row())?;
        let reason = why.reason(at.member(), row);
        let name = format!("{} on {}", row.name, member.display_name());
        Some(problems::reason_note(&name, &reason, theme))
    }

    fn column_width(&self, column: &flint_core::Column, chars: usize) -> f32 {
        if column.role == flint_core::ColumnRole::Name {
            layout::name_width(column, chars, self.marker_chars)
        } else {
            super::column_width(column, chars)
        }
    }

    /// The members' names, in the order rows number them.
    fn member_names(&self) -> Vec<&str> {
        let members = self.shown.list.members();
        members.iter().map(|m| m.display_name()).collect()
    }

    /// The columns to draw and their widths, by the rules of a single cluster's list
    /// ([`layout::Fit`]). Spare width goes to the Name column.
    fn layout(&self, available: Option<f32>) -> Vec<(usize, f32)> {
        let columns = &self.shown.columns;
        let mut drawn: Vec<(usize, f32)> =
            list_model::drawn_columns(columns, self.show_wide, self.node_pools)
                .into_iter()
                .map(|i| {
                    (
                        i,
                        self.column_width(&columns[i], self.widths.chars(i, &columns[i])),
                    )
                })
                .collect();
        let Some(room) = available else {
            return drawn;
        };
        let beside_detail = self.selected.is_some();
        let sorted = self
            .applied_sort
            .as_ref()
            .and_then(|sort| self.shown.list.column_index(&sort.column));
        layout::Fit {
            columns,
            cluster: Some(layout::ClusterColumn {
                at: CLUSTER_COLUMN,
                min: layout::cluster_min(&self.member_names(), self.shown.any_tag()),
            }),
            room,
            beside_detail,
            rules: list_model::ShedRules {
                ready_repeats_status: self
                    .shown
                    .kind
                    .as_ref()
                    .is_some_and(|kind| list_model::ready_repeats_status(kind.as_str())),
                one_namespace: self.rows_in_one_namespace,
            },
            usage: self.shown.usage.widths,
            marker_chars: self.marker_chars,
        }
        .apply(&mut drawn, |i| sorted == Some(i));
        let room = room - super::SCROLLBAR_TRACK;
        if let Some(name) = columns
            .iter()
            .position(|c| c.role == flint_core::ColumnRole::Name)
        {
            let wanted = self.widths.wanted(name, &columns[name]);
            let wanted = wanted as f32 * CHAR_WIDTH + CELL_PADDING;
            list_model::widen_name(&mut drawn, columns, room, wanted);
        }
        if beside_detail {
            super::stretch_to_room(&mut drawn, room);
        }
        drawn
    }

    fn select_line(&mut self, line: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.out_of_date() {
            return;
        }
        let Some(CombinedLine::Row(at)) = self.view.line(line) else {
            return;
        };
        let Some(id) = self.shown.list.row_id(at) else {
            return;
        };
        // Drawn from an earlier filter, with the new view still being computed.
        if self.problems_hide(&id) {
            return;
        }
        // Any choice of a row ends a wait for another.
        let named = self.pending_object.take().is_some();
        let before = self.selection_now();
        window.focus(&self.focus, cx);
        self.selected_line = Some(line);
        self.selected_seen = model::row_seen(&self.shown, at);
        self.scroll.scroll_to_item(line, ScrollStrategy::Top);
        if self.selected.as_ref() != Some(&id) {
            self.selection_before = Some(before);
            self.revealed_revision = named && self.hides_revision(&self.shown, &id);
            self.selected = Some(id.clone());
            self.selected_gone = false;
            self.selection_moved(cx);
            cx.emit(CombinedListEvent::Selected(Some(id)));
        }
        cx.notify();
    }

    fn on_select_row(
        &mut self,
        action: &SelectCombinedRow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = CombinedRowId {
            cluster: action.cluster.as_str().into(),
            uid: action.uid.as_str().into(),
        };
        if self.out_of_date() {
            return;
        }
        let Some(line) = model::line_of(&self.shown.list, &self.view, &id) else {
            return;
        };
        if self.selected.as_ref() == Some(&id) {
            window.focus(&self.focus, cx);
            cx.emit(CombinedListEvent::Reopened(id));
        } else {
            self.select_line(line, window, cx);
        }
    }

    /// Enter on the rows: asks for the selected row again, by its cluster and uid. The key stays
    /// with a control or dialog that has focus.
    fn on_open_selected(
        &mut self,
        _: &OpenSelectedRow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.focus.is_focused(window)
            || gpui_kit::component::WindowExt::has_active_dialog(window, cx)
        {
            cx.propagate();
            return;
        }
        let Some(id) = self.selected.clone() else {
            return;
        };
        if !self.out_of_date() && model::line_of(&self.shown.list, &self.view, &id).is_some() {
            cx.emit(CombinedListEvent::Reopened(id));
        }
    }

    fn on_prev(&mut self, _: &SelectPrev, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(line) = model::step_row(&self.view, self.selected_line, false) {
            self.select_line(line, window, cx);
        }
    }

    fn on_next(&mut self, _: &SelectNext, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(line) = model::step_row(&self.view, self.selected_line, true) {
            self.select_line(line, window, cx);
        }
    }

    fn on_first(&mut self, _: &SelectFirst, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(line) = model::edge_row(&self.view, false) {
            self.select_line(line, window, cx);
        }
    }

    fn on_last(&mut self, _: &SelectLast, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(line) = model::edge_row(&self.view, true) {
            self.select_line(line, window, cx);
        }
    }

    fn select_first_if_none(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected.is_none()
            && !self.out_of_date()
            && let Some(line) = model::edge_row(&self.view, false)
        {
            self.select_line(line, window, cx);
        }
    }

    fn on_focus_filter(&mut self, _: &FocusFilter, window: &mut Window, cx: &mut Context<Self>) {
        self.select_first_in = None;
        let focus = self.filter.focus_handle(cx);
        window.focus(&focus, cx);
    }

    fn escape_filter(&mut self, _: &EscapeFilter, window: &mut Window, cx: &mut Context<Self>) {
        self.select_first_in = None;
        super::escape_filter(&self.filter, &self.focus, window, cx);
        cx.notify();
    }

    /// Back to the rows from the filter; the filter keeps its text.
    fn on_focus_rows(&mut self, _: &FocusRows, window: &mut Window, cx: &mut Context<Self>) {
        self.select_first_in = None;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    /// Down in the filter: back to the rows, on the first if none is selected. While rows are
    /// computing it waits for them, so it never lands on a row the filter hides.
    fn on_select_from_filter(
        &mut self,
        _: &SelectFromFilter,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus, cx);
        if self.computing {
            self.select_first_in = Some(window.window_handle());
        } else {
            self.select_first_if_none(window, cx);
        }
        cx.notify();
    }

    /// Left and Right scroll the table sideways, as in a single cluster's list.
    fn scroll_sideways(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.focus.is_focused(window) && super::scroll_by_key(&self.hscroll, &event.keystroke) {
            cx.stop_propagation();
            cx.notify();
        }
    }

    fn on_close(&mut self, _: &CloseDetail, _: &mut Window, cx: &mut Context<Self>) {
        self.clear_selection(cx);
    }

    fn on_sort(&mut self, action: &SortCombined, _: &mut Window, cx: &mut Context<Self>) {
        let key = ColumnKey {
            key: action.key.clone(),
            occurrence: action.occurrence,
        };
        self.toggle_sort(&key, cx);
    }

    fn on_filter_cluster(
        &mut self,
        action: &ToggleClusterFilter,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_cluster_filter(&action.cluster, cx);
    }

    fn on_toggle_group(
        &mut self,
        action: &ToggleClusterGroup,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_group(&action.cluster, cx);
    }

    fn on_group_by(&mut self, _: &ToggleGroupByCluster, _: &mut Window, cx: &mut Context<Self>) {
        self.set_group_by_cluster(!self.query.group_by_cluster, cx);
    }

    /// Asking for the order while the list is not grouped groups it too.
    fn on_worst_first(
        &mut self,
        _: &ToggleGroupsWorstFirst,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.has_problem_filter() {
            return;
        }
        self.worst_first = !(self.worst_first && self.query.group_by_cluster);
        self.query.group_by_cluster = true;
        self.recompute(cx);
        cx.notify();
    }

    fn on_wide(&mut self, _: &ToggleCombinedWide, _: &mut Window, cx: &mut Context<Self>) {
        self.show_wide = !self.show_wide;
        self.drawn = self.layout(self.laid_out_width);
        self.recompute(cx);
        cx.notify();
    }

    fn on_old_revisions(
        &mut self,
        _: &ToggleCombinedOldRevisions,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_old_revisions = !self.show_old_revisions;
        self.recompute(cx);
        cx.notify();
    }

    fn on_problems(&mut self, _: &ToggleCombinedProblems, _: &mut Window, cx: &mut Context<Self>) {
        if !self.has_problem_filter() {
            return;
        }
        self.problems.toggle();
        self.reconcile_problem_selection(cx);
        self.recompute(cx);
        cx.notify();
    }

    /// Whether the Problems filter, as it is now, hides the row `id`. Judged on the newest
    /// source, then on the one drawn.
    fn problems_hide(&self, id: &CombinedRowId) -> bool {
        [&self.latest, &self.shown].into_iter().any(|source| {
            self.problem_keep(source)
                .is_some_and(|keep| problems_hide(source, &keep, id))
        })
    }

    /// What the Problems toggle keeps of `source`. Not while the list is narrowed to chosen
    /// objects: they were asked for by name, healthy or not, and the toggle applies again
    /// once the narrowing ends.
    fn problem_keep(&self, source: &CombinedSource) -> Option<MemberFilter> {
        if self.query.objects.is_some() {
            return None;
        }
        self.problems.member_filter(
            source.kind.as_ref(),
            source.list.members().iter().map(|m| m.cluster()),
        )
    }

    /// Ends a selection the filter hides, so its detail closes and it is no action's target.
    fn reconcile_problem_selection(&mut self, cx: &mut Context<Self>) {
        if self
            .selected
            .as_ref()
            .is_some_and(|id| self.problems_hide(id))
        {
            self.clear_selection(cx);
        }
    }

    /// Whether the Problems toggle applies to the kind shown.
    pub(in super::super) fn has_problem_filter(&self) -> bool {
        self.shown
            .kind
            .as_ref()
            .is_some_and(|kind| ProblemListKind::of(kind).is_some())
    }

    /// The namespaces and clusters the list is narrowed to. Empty means all.
    pub(in super::super) fn problem_scope(&self) -> (Vec<String>, Vec<String>) {
        (self.query.namespaces.clone(), self.query.clusters.clone())
    }

    /// Takes the newest problems of the members.
    pub fn set_problems(
        &mut self,
        values: std::collections::HashMap<ClusterId, ClusterProblems>,
        cx: &mut Context<Self>,
    ) {
        if self.problems.update(values) {
            if self.problems.is_on() {
                self.reconcile_problem_selection(cx);
            }
            if self.problems.is_on() || self.orders_by_problems(&self.latest) {
                self.recompute(cx);
            }
            cx.notify();
        }
    }

    /// Names the members whose problems could not be checked, and counts the rows not checked
    /// yet, with the toggle on.
    pub(in super::super) fn problems_note(&self) -> Option<String> {
        let kind = self.shown.kind.as_ref()?;
        let members = self.shown.list.members();
        problems::joined([
            self.problems.unchecked_note(
                kind,
                &self.label,
                members.iter().map(|m| (m.cluster(), m.display_name())),
            ),
            self.problems.awaiting_note(),
        ])
    }

    fn render_lines(
        &mut self,
        range: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let focused = self.focus.is_focused(window);
        let this = cx.weak_entity();
        let cx: &Context<Self> = cx;
        let theme = cx.theme();
        let now = unix_now();
        let ready_col = list_model::ready_column(&self.shown.columns);
        let cluster_width = self
            .drawn
            .iter()
            .find(|&&(col, _)| col == CLUSTER_COLUMN)
            .map_or(0., |&(_, width)| width);
        let tagged = self.shown.any_tag();
        let labels = layout::cluster_labels(&self.member_names(), tagged, cluster_width);
        let gaps = self.gaps();
        let keep = self.applied.keep.as_ref();
        let unjudged = |at: RowRef| {
            let snapshot = self.shown.list.members()[at.member()].snapshot();
            keep.zip(snapshot.rows.get(at.row()))
                .is_some_and(|(keep, row)| keep.awaits_check(at.member(), row))
        };
        let mut elements = Vec::with_capacity(range.len());
        for ix in range {
            match self.view.line(ix) {
                Some(CombinedLine::Header(group)) => {
                    elements.push(self.render_group(group, gaps[group.member], theme));
                }
                Some(CombinedLine::Row(at)) => {
                    let label = labels.get(at.member()).map_or("", String::as_str);
                    elements.push(self.render_row(
                        &this,
                        ix,
                        at,
                        label,
                        unjudged(at),
                        ready_col,
                        now,
                        focused,
                        theme,
                    ));
                }
                None => break,
            }
        }
        elements
    }

    fn render_group(&self, group: CombinedGroup, gap: Option<Gap>, theme: &Theme) -> AnyElement {
        let member = &self.shown.list.members()[group.member];
        let cluster = member.cluster().to_owned();
        h_flex()
            .id(SharedString::from(format!("group-{cluster}")))
            .aria_label(format!("{} ({})", member.display_name(), group.count))
            .h(at_base(self.row_height()))
            .w_full()
            .px_2()
            .gap_2()
            .bg(theme.table_head)
            .border_b_1()
            .border_color(theme.table_row_border)
            .text_xs()
            .font_semibold()
            .cursor_pointer()
            .hover(|el| el.bg(theme.table_hover))
            .on_click(registry::on_click_in(
                self.focus.clone(),
                ToggleClusterGroup {
                    cluster: cluster.clone(),
                },
            ))
            .child(pinned::keep(
                h_flex()
                    .gap_2()
                    .child(
                        Icon::new(if group.collapsed {
                            IconName::ChevronRight
                        } else {
                            IconName::ChevronDown
                        })
                        .xsmall(),
                    )
                    .when_some(member.tag(), |el, tag| {
                        el.child(tag_dot(&cluster, tag, theme))
                    })
                    .child(member.display_name().to_owned())
                    .child(
                        div()
                            .text_color(theme.muted_foreground)
                            .font_features(tabular_figures())
                            .child(group.count.to_string()),
                    )
                    .children(
                        self.member_problems(&cluster)
                            .map(|badge| members::problem_mark("group", &cluster, badge, theme)),
                    )
                    .when_some(gap, |el, gap| {
                        el.child(
                            div()
                                .id(SharedString::from(format!("group-gap-{cluster}")))
                                .font_normal()
                                .text_color(theme.warning)
                                .aria_label(gap.text())
                                .child(gap.text())
                                .test_support(),
                        )
                    }),
                &self.hscroll,
                false,
            ))
            .test_support()
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_row(
        &self,
        list_entity: &WeakEntity<Self>,
        ix: usize,
        at: RowRef,
        cluster_label: &str,
        unjudged: bool,
        ready_col: Option<usize>,
        now: i64,
        focused: bool,
        theme: &Theme,
    ) -> AnyElement {
        let list = &self.shown.list;
        let columns = &self.shown.columns;
        let member = &list.members()[at.member()];
        let Some(info) = list.row_info(at) else {
            return div().h(at_base(self.row_height())).into_any_element();
        };
        let row = &member.snapshot().rows[at.row()];
        let ready = ready_col.and_then(|col| list.ready_facts(at, col));
        let ready_health = ready.map(ReplicaFacts::health);
        let muted = !member.state().is_current() || ready_health == Some(Health::Grey);
        let is_selected = self
            .selected
            .as_ref()
            .is_some_and(|id| &*id.cluster == member.cluster() && &*id.uid == info.uid);
        let health = self
            .shown
            .kind
            .as_ref()
            .is_some_and(|kind| list_model::has_health_columns(kind.as_str()));
        let text_of = |col: usize| match list.cell(at, col, now) {
            CombinedCell::Value(text) => text.into_owned(),
            _ => String::new(),
        };
        let finished = health && list_model::row_finished(columns, text_of);
        let namespace_hidden = !self
            .drawn
            .iter()
            .any(|&(col, _)| columns[col].role == flint_core::ColumnRole::Namespace);
        let ncols = columns.len().max(1);
        let secrets = self.shown.is_secret_list();
        let mut el = h_flex()
            .id(SharedString::from(row_id(member.cluster(), info.uid)))
            .h(at_base(self.row_height()))
            .w_full()
            .relative()
            .when(is_selected, |el| {
                let style = super::super::theme::selected_row_style(theme, focused);
                el.bg(style.fill)
                    .hover(move |el| el.bg(style.hover_fill))
                    .child(pinned::keep(
                        super::super::theme::selection_edge_with_width(
                            style.edge_color,
                            px(0.),
                            style.edge_width,
                        ),
                        &self.hscroll,
                        false,
                    ))
                    .when_some(style.focus_ring, |el, ring| {
                        el.child(super::super::theme::selected_row_focus_ring(ring))
                    })
            })
            .when(!is_selected, |el| el.hover(|el| el.bg(theme.table_hover)))
            .when(muted, |el| el.text_color(theme.muted_foreground))
            .on_click(registry::on_click_in(
                self.focus.clone(),
                SelectCombinedRow {
                    cluster: member.cluster().to_owned(),
                    uid: info.uid.to_owned(),
                },
            ));
        let mut long_press = None;
        if self.row_menus.has_builder() {
            // A right-click selects the row (a mouse down, before the menu opens on it), so the
            // menu acts on it, on the row's own cluster.
            let id = CombinedRowId {
                cluster: member.cluster().into(),
                uid: info.uid.into(),
            };
            let select = registry::on_click_in::<(), _>(
                self.focus.clone(),
                SelectCombinedRow {
                    cluster: id.cluster.to_string(),
                    uid: id.uid.to_string(),
                },
            );
            let menu_list = list_entity.clone();
            let press = row_menu::row_press(
                move |event, window, cx| {
                    // Before the selection, so the workspace knows the row is pressed for its menu
                    // when the selection reaches it.
                    let _ = menu_list.update(cx, |_, cx| cx.emit(CombinedListEvent::MenuPressed));
                    select(event, window, cx);
                },
                id,
                list_entity.clone(),
            );
            let on_right = press.clone();
            long_press = Some(press);
            // not-an-action: opens the menu; `row_press` selects through the registry.
            el = el.on_mouse_down(MouseButton::Right, move |event, window, cx| {
                on_right(event.position, window, cx);
                cx.stop_propagation();
            });
        }
        let mut cells = Vec::with_capacity(self.drawn.len());
        for &(col, width) in &self.drawn {
            let cell = self.shown.cell(at, col, now);
            let ready = ready.filter(|_| ready_col == Some(col));
            let health_dot = ready.and(ready_health);
            let dot = match &cell {
                CombinedCell::Cluster { tag, .. } => *tag,
                _ => None,
            };
            let role = columns[col].role;
            let usage_column = list_usage::is_usage(role);
            let values = usage_column.then(|| self.shown.usage_values(at)).flatten();
            let bar = values.and_then(|(v, t)| v.bar(role, at.row(), t));
            let hover = usage_column
                .then(|| self.shown.usage_hover(at, role))
                .flatten();
            let usage_widths = self.shown.usage.widths;
            let slot_chars = usage_widths.slot_chars(role);
            let bar_width = super::usage_bar_width(role, width, slot_chars);
            let bar_room = super::bar_room(role, bar_width, usage_widths);
            let masked = matches!(cell, CombinedCell::Masked);
            let raw = move || match cell {
                CombinedCell::Cluster { name, .. } => SharedString::from(name.to_owned()),
                CombinedCell::Value(text) => SharedString::from(text.into_owned()),
                CombinedCell::Blank | CombinedCell::Masked => SharedString::default(),
            };
            let is_name = role == flint_core::ColumnRole::Name;
            let list_model::CellStyle {
                shown,
                tooltip,
                tone,
                numeric,
                mono,
            } = list_model::CellStyle::of(
                &columns[col],
                raw,
                list_model::text_width(
                    &columns[col],
                    row,
                    secrets,
                    width
                        - ready_room(health_dot)
                        - bar_room
                        - problems::unjudged_room(unjudged, role),
                ),
                list_model::RowFlags {
                    stale: muted,
                    health: health && col != CLUSTER_COLUMN,
                    finished,
                    masked,
                },
            );
            let tooltip = hover
                .map(SharedString::from)
                .or_else(|| ready_tooltip(ready, &shown, tooltip));
            // Cut so that no two clusters of the list read the same.
            let (shown, tooltip) = if col == CLUSTER_COLUMN {
                let full = member.display_name();
                let tip = (cluster_label != full).then(|| SharedString::from(full.to_owned()));
                (SharedString::from(cluster_label.to_owned()), tip)
            } else {
                (shown, tooltip)
            };
            let tooltip = match info.namespace {
                Some(namespace) if namespace_hidden && is_name => {
                    Some(SharedString::from(format!("{namespace}/{}", info.name)))
                }
                _ => tooltip,
            };
            cells.push(
                div()
                    .id(("cell", ix * ncols + col))
                    .h_full()
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .min_w_0()
                    .w(at_base(width))
                    .flex_none()
                    .when(mono, |el| el.font_family(theme.mono_font_family.clone()))
                    .map(|el| match tone {
                        // As in the single-cluster list: a healthy status reads green.
                        list_model::Tone::Normal
                            if health
                                && col != CLUSTER_COLUMN
                                && !muted
                                && list_model::healthy_status(&columns[col].name, &shown) =>
                        {
                            el.text_color(theme.success)
                        }
                        list_model::Tone::Normal => el,
                        list_model::Tone::Danger => el.text_color(theme.danger),
                        list_model::Tone::Warning => el.text_color(theme.warning),
                        list_model::Tone::Muted => el.text_color(theme.muted_foreground),
                    })
                    .when(numeric, |el| {
                        el.justify_end().font_features(tabular_figures())
                    })
                    .when_some(dot, |el, tag| {
                        el.child(tag_dot(member.cluster(), tag, theme))
                    })
                    .when_some(health_dot, |el, health| el.child(ready_dot(health, theme)))
                    .when_some(bar, |el, bar| {
                        el.gap(px(super::USAGE_BAR_GAP)).child(super::usage_bar(
                            bar,
                            bar_width,
                            theme,
                            format!("usage-bar-{}-{}-{role:?}", member.cluster(), info.uid),
                        ))
                    })
                    .child(super::value_slot(
                        shown,
                        usage_column.then_some(slot_chars),
                        bar,
                        theme,
                    ))
                    .when(is_name, |el| {
                        let id = format!("{}/{}", member.cluster(), info.uid);
                        el.children(managed::marker(&id, row, secrets, theme))
                            .children(
                                (!secrets)
                                    .then(|| super::super::held::marker(&id, row, theme))
                                    .flatten(),
                            )
                            .when(unjudged, |el| {
                                el.child(problems::unjudged_marker(&id, theme))
                            })
                    })
                    .when_some(tooltip, |el, text| el.tooltip(list_tooltip(text)))
                    .into_any_element(),
            );
        }
        let reason = self.why.as_ref().map(|why| {
            problems::reason_line(
                &format!("{}/{}", member.cluster(), info.uid),
                why.reason(at.member(), row),
                self.laid_out_width,
                &self.hscroll,
                theme,
            )
        });
        let cells = pinned::cells(cells, self.pins, &self.hscroll);
        problems::row_lines(el, cells, reason)
            .children(long_press.map(long_press_area))
            .test_support()
            .into_any_element()
    }

    fn render_header(&self, theme: &Theme) -> impl IntoElement {
        let header = h_flex()
            .h(at_base(super::COLUMN_HEADER_HEIGHT))
            .w_full()
            .flex_none()
            .bg(theme.table_head)
            .text_color(theme.table_head_foreground)
            .text_xs();
        let combined = self.shown.list.columns();
        let mut cells = Vec::with_capacity(self.drawn.len());
        for &(col, width) in &self.drawn {
            let column = &combined[col];
            let sorted = self
                .applied_sort
                .as_ref()
                .filter(|s| s.column == column.key)
                .map(|s| s.descending);
            let sortable = !self.shown.masked[col];
            let numeric = list_model::is_numeric(&self.shown.columns[col]);
            let name = column.name.to_string();
            let tip = if column.description.is_empty() {
                name.clone()
            } else {
                format!("{name}\n{}", column.description)
            };
            let click = SortCombined {
                key: column.key.key.clone(),
                occurrence: column.key.occurrence,
            };
            let focus = self.focus.clone();
            cells.push(
                super::HeaderCell {
                    id: header_id(&column.key),
                    name,
                    tip,
                    width,
                    sorted,
                    sortable,
                    numeric,
                    centered: false,
                }
                .render(theme, Some(focus), click)
                .into_any_element(),
            );
        }
        header
            .children(pinned::cells(cells, self.pins, &self.hscroll))
            .child(div().flex_1())
    }

    fn namespaced(&self) -> bool {
        self.shown
            .list
            .members()
            .iter()
            .any(|member| member.snapshot().namespaced)
    }

    fn render_toolbar(&self, theme: &Theme) -> impl IntoElement {
        let wide = list_model::has_wide_columns(&self.shown.columns);
        let compact = super::compact_toolbar(self.laid_out_width);
        super::toolbar(theme, self.label.clone(), compact)
            .child(
                div()
                    .id("row-count")
                    .text_xs()
                    .flex_none()
                    .font_features(tabular_figures())
                    .text_color(theme.muted_foreground)
                    .child(self.count())
                    .test_support(),
            )
            .when(self.has_old_revisions_toggle(), |el| {
                el.child(self.render_old_revisions(theme))
            })
            .child(div().flex_1())
            .child(
                Button::new("toggle-group-by-cluster")
                    .xsmall()
                    .ghost()
                    .label(if compact { "Group" } else { "Group by Cluster" })
                    .accessibility_label("Group by Cluster")
                    .tooltip("Group by Cluster")
                    .selected(self.query.group_by_cluster)
                    .on_click(registry::on_click_in(
                        self.focus.clone(),
                        ToggleGroupByCluster,
                    )),
            )
            .when(
                self.query.group_by_cluster && self.has_problem_filter(),
                |el| {
                    el.child(
                        Button::new("toggle-groups-worst-first")
                            .xsmall()
                            .ghost()
                            .label(if compact { "Worst" } else { "Worst First" })
                            .accessibility_label("Worst First")
                            .tooltip("Put the clusters with the worst problems first")
                            .selected(self.worst_first)
                            .toggled(self.worst_first)
                            .on_click(registry::on_click_in(
                                self.focus.clone(),
                                ToggleGroupsWorstFirst,
                            )),
                    )
                },
            )
            .when(self.has_problem_filter(), |el| {
                el.child(
                    problems::toggle_button(self.problems.is_on(), self.laid_out_width).on_click(
                        registry::on_click_in(self.focus.clone(), ToggleCombinedProblems),
                    ),
                )
            })
            .when(wide, |el| {
                el.child(
                    Button::new("toggle-wide")
                        .xsmall()
                        .outline()
                        .label("Wide")
                        .selected(self.show_wide)
                        .toggled(self.show_wide)
                        .when(self.show_wide, |button| {
                            button.primary().icon(IconName::Check)
                        })
                        .tooltip("Show the extra columns of kubectl get -o wide")
                        .on_click(registry::on_click_in(
                            self.focus.clone(),
                            ToggleCombinedWide,
                        )),
                )
            })
            .when(self.namespaced(), |el| {
                el.child(super::namespace_button(self.namespaces()))
            })
            .child(super::filter_box(
                &self.filter,
                FILTER_TOOLTIP,
                None,
                self.zoom,
            ))
    }

    /// Whether the toolbar offers to show or hide old revisions: on a ReplicaSets list, with some
    /// hidden or shown at the user's ask.
    pub(in super::super) fn has_old_revisions_toggle(&self) -> bool {
        self.shown
            .kind
            .as_ref()
            .is_some_and(|kind| kind.as_str() == list_model::OLD_REVISION_KIND)
            && (self.old_revisions_hidden > 0 || self.show_old_revisions)
    }

    /// How many old ReplicaSet revisions are hidden, and the toggle that shows them, as on a
    /// single cluster's list.
    fn render_old_revisions(&self, theme: &Theme) -> impl IntoElement {
        let text = list_model::old_revisions_text(self.old_revisions_hidden);
        h_flex()
            .gap_1()
            .min_w_0()
            .when_some(text, |el, text| {
                el.child(
                    div()
                        .id("old-revisions-hidden")
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(text.clone())
                        .tooltip(move |window, cx| Tooltip::new(text.clone()).build(window, cx))
                        .test_support(),
                )
            })
            .child(
                Button::new("toggle-old-revisions")
                    .xsmall()
                    .ghost()
                    .flex_none()
                    .label(if self.show_old_revisions {
                        "Hide"
                    } else {
                        "Show"
                    })
                    .tooltip(if self.show_old_revisions {
                        "Hide old ReplicaSet revisions"
                    } else {
                        "Show old ReplicaSet revisions"
                    })
                    .on_click(registry::on_click_in(
                        self.focus.clone(),
                        ToggleCombinedOldRevisions,
                    )),
            )
    }

    /// One note per member: its tag, name, row count, problems and sync state. Clicking it
    /// filters the list to that cluster.
    fn render_members(&self, theme: &Theme) -> impl IntoElement {
        let list = &self.shown.list;
        let chosen = &self.query.clusters;
        h_flex()
            .id("combined-members")
            .flex_wrap()
            .flex_none()
            .px_3()
            .py_1()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .text_xs()
            .children(list.members().iter().enumerate().map(|(i, member)| {
                let cluster = member.cluster().to_owned();
                let active = chosen.contains(&cluster);
                let signed_out = self.help.signed_out.contains(&cluster);
                let count = self.member_count(i);
                h_flex()
                    .id(SharedString::from(format!("member-{cluster}")))
                    .aria_label(member.display_name().to_owned())
                    .gap_1()
                    .px_1()
                    .rounded_sm()
                    .cursor_pointer()
                    .when(active, |el| el.bg(theme.table_active))
                    .hover(|el| el.bg(theme.table_hover))
                    .on_click(registry::on_click_in(
                        self.focus.clone(),
                        ToggleClusterFilter {
                            cluster: cluster.clone(),
                        },
                    ))
                    .when_some(member.tag(), |el, tag| {
                        el.child(tag_dot(&cluster, tag, theme))
                    })
                    .child(member.display_name().to_owned())
                    .child(
                        div()
                            .text_color(theme.muted_foreground)
                            .font_features(tabular_figures())
                            .child(count.clone())
                            .test_text(count),
                    )
                    .children(
                        self.member_problems(&cluster)
                            .map(|badge| members::problem_mark("member", &cluster, badge, theme)),
                    )
                    .child(match self.help.waits.get(&cluster) {
                        Some(wait) => render_member_wait(&cluster, wait, theme),
                        None if signed_out => self.render_member_sign_in(&cluster, theme),
                        None => state_chip(member.state(), self.shown.feeds[i], theme),
                    })
                    .when(
                        member.row_count() > 0 && keeps_older_rows(member.state()),
                        |el| el.child(members::older_rows(&cluster, theme)),
                    )
                    .children(self.help.chip_action(&cluster, member.display_name()))
                    .when_some(self.shown.coverage[i].limit.as_ref(), |el, limit| {
                        let note = SharedString::from(model::limited_note(limit));
                        let detail = limit_detail(&self.label, limit);
                        el.child(
                            div()
                                .id(SharedString::from(format!("member-limited-{cluster}")))
                                .max_w(px(240.))
                                .truncate()
                                .text_color(theme.warning)
                                .child(note.clone())
                                .test_text(note)
                                .tooltip(move |window, cx| {
                                    Tooltip::new(detail.clone()).build(window, cx)
                                })
                                .test_support(),
                        )
                    })
                    .test_support()
            }))
    }

    /// A signed-out member's "Sign-in needed", which signs it in when clicked: on its own, so
    /// the chip's name and count still toggle the filter.
    /// (A member whose click waits for the sign-in slot shows [`render_member_wait`] instead.)
    fn render_member_sign_in(&self, cluster: &str, theme: &Theme) -> AnyElement {
        let chip = sign_in_chip(theme);
        match &self.help.sign_in {
            Some(sign_in) => div()
                .id(SharedString::from(format!("member-sign-in-{cluster}")))
                .cursor_pointer()
                .aria_label(sign_in.label(cluster))
                .child(chip)
                // not-an-action: the click is the consent for one sign-in run.
                .on_click(sign_in.on_click(cluster))
                .test_support()
                .into_any_element(),
            None => chip,
        }
    }

    /// Marks the members that need the person on their chips, with what `help` offers each.
    pub(in super::super) fn set_member_help(
        &mut self,
        help: set_members::MemberHelp,
        cx: &mut Context<Self>,
    ) {
        let same = self.help.shows_same(&help);
        self.help = help;
        if !same {
            cx.notify();
        }
    }

    /// Names the members without this kind under the member notes (`None`: all have it).
    pub fn set_kind_note(&mut self, note: Option<String>, cx: &mut Context<Self>) {
        if self.kind_note != note {
            self.kind_note = note;
            cx.notify();
        }
    }

    #[cfg(test)]
    pub(in super::super) fn kind_note(&self) -> Option<&str> {
        self.kind_note.as_deref()
    }

    fn render_kind_note(&self, theme: &Theme) -> Option<impl IntoElement + use<>> {
        let note = SharedString::from(self.kind_note.clone()?);
        Some(
            div()
                .id("combined-kind-note")
                .flex_none()
                .px_3()
                .py_1()
                .border_b_1()
                .border_color(theme.border)
                .text_xs()
                .text_color(theme.warning)
                .aria_label(note.clone())
                .child(note)
                .test_support(),
        )
    }

    /// The toolbar's count. Until the first view lands, nothing is known to be filtered out.
    pub(super) fn count(&self) -> String {
        let total = self.shown.total_rows();
        let matched = if self.view_ready {
            self.view.matched()
        } else {
            total
        };
        let filtered = !self.query.text.trim().is_empty()
            || (self.namespaced() && !self.namespaces().is_empty())
            || !self.query.clusters.is_empty()
            || self.problems.is_on();
        list_model::count_text(matched, total, filtered)
    }

    /// What replaces the rows, if anything. Loading until the first view lands, since the
    /// empty view the list opens with says nothing about what matches.
    pub(super) fn empty_state(&self) -> Option<EmptyState> {
        if !self.view_ready || self.out_of_date() {
            return Some(EmptyState::Loading);
        }
        model::empty_state(
            &self.shown,
            &self.view,
            &self.applied.query.clusters,
            &self.message_gaps(),
        )
    }

    fn placeholder(&self, theme: &Theme) -> Option<AnyElement> {
        let empty = self.empty_state()?;
        let text = self.empty_text(empty);
        let title = h_flex()
            .id("list-placeholder-title")
            .gap_2()
            .text_sm()
            .aria_label(text.title.clone())
            .when(empty == EmptyState::Loading, |el| {
                el.child(Spinner::new().small())
            })
            .child(text.title)
            .test_support();
        Some(
            v_flex()
                .id("list-placeholder")
                .size_full()
                .justify_center()
                .items_center()
                .gap_1()
                .p_6()
                .overflow_hidden()
                .text_color(theme.muted_foreground)
                .child(title)
                .when_some(text.detail, |el, detail| {
                    el.child(
                        div()
                            .id("list-placeholder-detail")
                            .max_w(px(560.))
                            .text_xs()
                            .aria_label(detail.clone())
                            .child(detail)
                            .test_support(),
                    )
                })
                .test_support()
                .into_any_element(),
        )
    }
}

/// One background computation's result, for [`CombinedResourceList::install`].
struct Computed {
    view: CombinedView,
    /// The namespace filter left the rows of one namespace.
    one_namespace: bool,
    measured: MeasuredWidths,
    selected: Option<CombinedRowId>,
    tracked: Option<TrackedRow>,
    /// Rows shown only because the feed has not judged them yet.
    awaiting: usize,
    /// Old ReplicaSet revisions left out of the view.
    old_revisions_hidden: usize,
    applied: Applied,
}

/// `hide_old`: leave out old ReplicaSet revisions, as a single cluster's list does, all but the
/// selected row and the object it names, which waits to be selected.
#[expect(clippy::too_many_arguments, reason = "one background job's inputs")]
fn compute_view(
    source: &CombinedSource,
    query: &CombinedQuery,
    keep: Option<&MemberFilter>,
    hide_old: Option<Option<&ObjectIdentity>>,
    selected: Option<CombinedRowId>,
    seen: Option<RowSeen>,
    cached: Option<MeasuredWidths>,
    now: i64,
) -> Computed {
    let awaiting = AtomicUsize::new(0);
    let old_hidden = AtomicUsize::new(0);
    let members = source.list.members();
    let found: Vec<AtomicUsize> = members.iter().map(|_| AtomicUsize::new(0)).collect();
    let matched: Vec<AtomicUsize> = members.iter().map(|_| AtomicUsize::new(0)).collect();
    let pending = hide_old.flatten();
    let old_columns: Vec<Option<OldRevisionColumns>> = if hide_old.is_some() {
        members
            .iter()
            .map(|m| {
                OldRevisionColumns::for_list(m.snapshot().kind.as_str(), &m.snapshot().columns)
            })
            .collect()
    } else {
        Vec::new()
    };
    let is_selected = |member: usize, row: &flint_core::table::Row| {
        let cluster = members[member].cluster();
        selected
            .as_ref()
            .is_some_and(|id| *id.uid == *row.uid && &*id.cluster == cluster)
            || pending.is_some_and(|target| {
                target.cluster == cluster
                    && match &target.uid {
                        Some(uid) => **uid == *row.uid,
                        None => {
                            target.namespace.as_deref() == row.namespace.as_deref()
                                && *target.name == *row.name
                        }
                    }
            })
    };
    let view = source.list.compute_with_usage(
        query,
        now,
        |member, row| {
            found[member].fetch_add(1, Ordering::Relaxed);
            let kept = keep.is_none_or(|keep| {
                if keep.awaits_check(member, row) {
                    awaiting.fetch_add(1, Ordering::Relaxed);
                }
                keep.keeps(member, row)
            });
            if kept
                && old_columns
                    .get(member)
                    .copied()
                    .flatten()
                    .is_some_and(|columns| columns.is_old(row))
                && !is_selected(member, row)
            {
                old_hidden.fetch_add(1, Ordering::Relaxed);
                return false;
            }
            if kept {
                matched[member].fetch_add(1, Ordering::Relaxed);
            }
            kept
        },
        |at, role| {
            source
                .usage_values(at)
                .and_then(|(v, _)| v.amount(role, at.row()))
        },
    );
    // Widths follow the namespaces only, so typing or sorting moves no column.
    let measured = model::measure_scope(source, query, cached, now);
    let tracked = selected
        .as_ref()
        .map(|id| model::track_selection(source, &view, id, seen.as_ref(), now));
    let tallies = members
        .iter()
        .zip(found.into_iter().zip(matched))
        .map(|(member, (found, matched))| {
            let chosen =
                query.clusters.is_empty() || query.clusters.iter().any(|c| c == member.cluster());
            chosen.then(|| Tally {
                found: found.into_inner(),
                matched: matched.into_inner(),
            })
        })
        .collect();
    Computed {
        applied: Applied {
            query: query.clone(),
            keep: keep.cloned(),
            tallies,
        },
        view,
        one_namespace: query.namespaces.len() == 1,
        measured,
        selected,
        tracked,
        awaiting: awaiting.into_inner(),
        old_revisions_hidden: old_hidden.into_inner(),
    }
}

/// Whether the Problems toggle is what hides the row `id`, rather than a text filter or a group.
fn problems_hide(source: &CombinedSource, keep: &MemberFilter, id: &CombinedRowId) -> bool {
    let list = &source.list;
    list.members()
        .iter()
        .position(|m| m.cluster() == &*id.cluster)
        .is_some_and(|member| {
            list.find_row(member, &id.uid)
                .is_some_and(|row| !keep.keeps(member, row))
        })
}

/// A member whose Sign in click waits for the sign-in slot: what it waits for (`wait`, "waiting
/// for the sign-in of …"), and a Cancel that withdraws the click. The Cancel stops its click
/// there, so it never also toggles the chip's filter.
pub(in super::super) fn render_member_wait(cluster: &str, wait: &str, theme: &Theme) -> AnyElement {
    let action = CancelSignIn {
        cluster: cluster.to_owned(),
    };
    h_flex()
        .gap_1()
        .flex_none()
        .child(
            div()
                .id(SharedString::from(format!("member-sign-in-wait-{cluster}")))
                .text_color(theme.warning)
                .child(wait.to_owned())
                .aria_label(wait.to_owned())
                .test_support(),
        )
        .child(
            Button::new(SharedString::from(format!(
                "member-cancel-sign-in-{cluster}"
            )))
            .xsmall()
            .ghost()
            .label("Cancel")
            .on_click(move |event, window, cx| {
                cx.stop_propagation();
                registry::on_click(action.clone())(event, window, cx);
            }),
        )
        .into_any_element()
}

/// What a limited member's rows cover, in full. The set's namespace filter only narrows rows
/// already listed, so namespaces left out are picked once the member's cluster is selected.
pub(super) fn limit_detail(label: &str, limit: &flint_core::NamespaceLimit) -> String {
    let pick = NamespacePick::SelectCluster;
    if limit.listed.is_empty() {
        let failed = format!("Could not list {label} in any namespace: {}", limit.reason);
        match unlisted_text(limit, pick) {
            Some(unlisted) => {
                let stop = if failed.ends_with('.') { "" } else { "." };
                format!("{failed}{stop} {unlisted}")
            }
            None => failed,
        }
    } else {
        limited_text(label, limit, pick)
    }
}

/// A row's element id. Holds the cluster, since two clusters can hold one uid.
pub(in super::super) fn row_id(cluster: &str, uid: &str) -> String {
    format!("row-{cluster}/{uid}")
}

/// A header's element id, by column key, so two columns of one header stay apart.
fn header_id(key: &ColumnKey) -> String {
    format!("sort-{}-{}", key.key, key.occurrence)
}

impl RowMenuHost for CombinedResourceList {
    /// The row's cluster and uid: two members can hold one uid.
    type Row = CombinedRowId;

    fn row_menus(&self) -> &RowMenus<CombinedRowId> {
        &self.row_menus
    }

    fn row_menus_mut(&mut self) -> &mut RowMenus<CombinedRowId> {
        &mut self.row_menus
    }

    fn is_selected_row(&self, row: &CombinedRowId) -> bool {
        self.selected.as_ref() == Some(row)
    }

    fn is_listed_row(&self, row: &CombinedRowId) -> bool {
        !self.out_of_date()
            && model::line_of(&self.shown.list, &self.view, row).is_some()
            && !self.problems_hide(row)
    }

    fn rows_focus(&self) -> &FocusHandle {
        &self.focus
    }

    fn row_menu_name(row: &CombinedRowId) -> String {
        format!("row-menu-{}/{}", row.cluster, row.uid)
    }
}

impl Render for CombinedResourceList {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.drawn_since_tick = true;
        // Column widths are laid out at the default text size and drawn scaled with the text.
        self.zoom = text_size::zoom(window);
        self.revealing = false;
        let available = self.width_probe.available(self.zoom);
        self.laid_out_width = available;
        self.drawn = self.layout(available);
        self.why = self.find_why();
        self.pins = layout::pins(
            &self.drawn,
            &self.shown.columns,
            Some(CLUSTER_COLUMN),
            self.laid_out_width,
        );
        let open_menu = row_menu::drawn_row_menu(self, window, cx);
        let total_width: f32 = self.drawn.iter().map(|(_, w)| w).sum();
        let lines = self.view.line_count();
        let processor = cx.processor(Self::render_lines);
        let cx: &Context<Self> = cx;
        let theme = cx.theme();
        let body = match self.placeholder(theme) {
            Some(placeholder) => placeholder,
            None => div()
                .relative()
                .flex_1()
                .min_h_0()
                .w_full()
                .child(
                    div()
                        .id("list-hscroll")
                        .size_full()
                        .overflow_x_scroll()
                        .track_scroll(&self.hscroll)
                        .child(
                            v_flex()
                                .h_full()
                                .w_full()
                                .min_w(at_base(total_width + super::SCROLLBAR_TRACK))
                                .child(self.render_header(theme))
                                .child(
                                    uniform_list("rows", lines, processor)
                                        .track_scroll(&self.scroll)
                                        .flex_1()
                                        .text_sm()
                                        // Observed: the rows' own viewport, below the header.
                                        .test_support(),
                                ),
                        )
                        // Observed: automation presses a row wider than the pane where it is in view.
                        .test_support(),
                )
                .child(super::list_scrollbars(&self.hscroll, &self.scroll))
                .into_any_element(),
        };
        v_flex()
            .id("combined-list")
            .key_context(CONTEXT)
            .track_focus(&self.focus)
            .on_action(cx.listener(Self::on_prev))
            .on_action(cx.listener(Self::on_next))
            .on_action(cx.listener(Self::on_first))
            .on_action(cx.listener(Self::on_last))
            .on_action(cx.listener(Self::on_close))
            .on_action(cx.listener(Self::on_focus_filter))
            .on_action(cx.listener(Self::escape_filter))
            .on_action(cx.listener(Self::on_focus_rows))
            .on_action(cx.listener(Self::on_select_from_filter))
            .on_action(cx.listener(Self::on_select_row))
            .on_action(cx.listener(Self::on_sort))
            .on_action(cx.listener(Self::on_filter_cluster))
            .on_action(cx.listener(Self::on_toggle_group))
            .on_action(cx.listener(Self::on_group_by))
            .on_action(cx.listener(Self::on_worst_first))
            .on_action(cx.listener(Self::on_wide))
            .on_action(cx.listener(Self::on_old_revisions))
            .on_action(cx.listener(Self::on_problems))
            .on_action(cx.listener(Self::on_show_all))
            .on_action(cx.listener(Self::show_selected_row_menu))
            .on_key_down(cx.listener(Self::scroll_sideways))
            .size_full()
            .min_w_0()
            .relative()
            .child(self.width_probe.element())
            .child(self.render_toolbar(theme))
            .child(self.render_members(theme))
            .children(self.render_kind_note(theme))
            .children(self.shown.usage.hint.clone().map(|text| {
                notice("list-usage-hint", text.clone(), theme.muted_foreground)
                    .aria_label(text)
                    .test_support()
            }))
            .children(self.problems_note().map(|text| {
                notice(problems::UNCHECKED_BANNER, text.clone(), theme.warning)
                    .aria_label(text)
                    .test_support()
            }))
            .children(self.objects_label.clone().map(|label| {
                h_flex()
                    .id("combined-objects-note")
                    .flex_none()
                    .gap_2()
                    .px_3()
                    .py_1()
                    .text_xs()
                    .border_b_1()
                    .border_color(theme.border)
                    .aria_label(format!("Showing only {label}"))
                    // A long one wraps, so Show All stays in a narrow pane.
                    .child(
                        div()
                            .min_w_0()
                            .whitespace_normal()
                            .child(format!("Showing only {label}")),
                    )
                    .child(
                        Button::new("combined-show-all")
                            .flex_none()
                            .xsmall()
                            .ghost()
                            .label("Show All")
                            .on_click(registry::on_click_in(
                                self.focus.clone(),
                                ShowAllCombinedRows,
                            )),
                    )
                    .test_support()
            }))
            .child(body)
            .children(self.selected_reason(theme))
            .when(self.focus.is_focused(window), |el| {
                el.child(
                    super::super::theme::pane_focus_ring(theme)
                        .id("combined-list-focus-ring")
                        .test_support(),
                )
            })
            .children(open_menu)
    }
}

#[cfg(test)]
#[path = "list_combined_tests.rs"]
mod tests;
