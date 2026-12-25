//! The generic resource list (#9): one kind on one cluster, as a virtualized table.
//!
//! Rows come from a core [`flint_core::Subscription`]; filtering and sorting run on the core's
//! threads ([`CoreHandle::compute_view`]) and column measuring on GPUI's background executor.
//! The UI thread only lays out the rows in view (ADR-0002), so a list of 10,000 rows draws like
//! a list of 50, however fast the watch changes.

use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use super::detail::DetailView;
use super::list_namespaces::{self, NamespaceCell};
use super::list_usage::{self, ListUsage, UsageSource, UsageSubject};
use super::list_usage_bar;
use crate::ui::text_size::{self, at_base};
use flint_core::namespace_summary::NamespaceSummary;
use flint_core::redact::{is_masked_column, is_secret_list};
use flint_core::replicas::{Health, ReplicaFacts};
use flint_core::table::unix_now;
use flint_core::{
    Cell, ClusterId, ColumnRole, CoreHandle, Feed, KindId, KindSnapshot, ListFormat, NavEntry, Row,
    SyncState, ViewQuery,
};
use gpui_kit::base::{TestSupportExt as _, TestTextExt as _};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::{Scrollbar, ScrollbarMode};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Selectable as _, Sizable as _, StyledExt as _, Theme, h_flex,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use list_model::{CELL_PADDING, CHAR_WIDTH};

use super::list_model::{self, ColumnWidths, OldRevisionColumns, OldRevisions, SortSpec};
use super::notice::notice;
use super::row_menu::{self, RowMenu, RowMenuHost, RowMenus};
use flint_core::settings::SavedColumnWidths;

use super::registry::{
    self, CloseDetail, SelectFirst, SelectLast, SelectNext, SelectPrev, SelectRow,
    ShowAllNamespaces, ShowMetricsInstall, SortBy, ToggleOldRevisions, ToggleProblemsOnly,
    ToggleWide,
};

/// The list's key context; the registry binds the list's keys in it.
pub const CONTEXT: &str = "ResourceList";
pub const ROW_HEIGHT: f32 = 30.;
const COLUMN_HEADER_HEIGHT: f32 = ROW_HEIGHT + 2.;

// the kit's tooltips paint plain text that view tests cannot observe.
#[cfg(test)]
thread_local! {
    static LIST_TOOLTIPS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}
/// How narrow Namespace gets in a tight list (characters), so status columns fit. It keeps room
/// for its header and the sort arrow, as measured. Name stops at [`list_model::NAME_MIN_CHARS`].
const SQUEEZED_NAMESPACE_CHARS: usize = 11;

/// The least a Status column keeps beside an open detail, in characters, before it is left out.
const SQUEEZED_STATUS_CHARS: usize = 9;

/// Cap on the Name column's drawn width in characters, so one long name does not push Namespace
/// far away and cramp metric columns. Longer names truncate in the middle with a tooltip.
const NAME_CAP_CHARS: usize = 36;

/// Approximate advance of one character in narrow numeric columns (Ready, Restarts, Age) and
/// their compact uppercase headers.
const NUMERIC_CHAR_WIDTH: f32 = 7.0;

const FILTER_PLACEHOLDER: &str = "Filter /";
const FILTER_TOOLTIP: &str = "Filter by name, label, managed";

/// Measure the pane even when a placeholder replaces the scrolling table.
#[derive(Default)]
pub(super) struct WidthProbe(Rc<std::cell::Cell<Pixels>>);

impl WidthProbe {
    pub(super) fn available(&self, zoom: f32) -> Option<f32> {
        let width = self.0.get();
        (width > px(0.)).then(|| f32::from(width) / zoom)
    }

    pub(super) fn element(&self) -> impl IntoElement + use<> {
        let width = self.0.clone();
        canvas(
            move |bounds, window, _| {
                // Render reads the previous layout. Request the redraw here so even a
                // single resize (e.g. opening detail) gets a frame at the new width.
                if width.replace(bounds.size.width) != bounds.size.width {
                    window.request_animation_frame();
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .top_0()
        .left_0()
        .w_full()
        .h(px(0.))
    }
}

// The last measured pane width is already adjusted for text scaling. Before the first layout
// the width is unknown and counts as wide, so a wide list never flashes the compact toolbar.
fn compact_toolbar(width: Option<f32>) -> bool {
    width.is_some_and(|width| width < 500.)
}

fn toolbar(theme: &Theme, label: String, compact: bool) -> Div {
    h_flex()
        .h(px(super::workspace::HEADER_HEIGHT))
        .when(compact, |el| el.px(px(3.)).gap(px(2.)))
        .when(!compact, |el| el.px_3().gap_2())
        .flex_none()
        .min_w_0()
        .overflow_hidden()
        .border_b_1()
        .border_color(theme.border)
        // When the pane is narrow the filter gives way first, down to its minimum; only then
        // does the kind's name truncate, so the filter stays usable (UP-21).
        .child(
            div()
                .id("list-kind")
                .test_support()
                .text_sm()
                .font_semibold()
                .flex_shrink(1.)
                .min_w(px(40.))
                .max_w(px(200.))
                .truncate()
                .child(label),
        )
}

fn filter_box(
    filter: &Entity<InputState>,
    hint: &'static str,
    namespaces: Option<&[String]>,
    zoom: f32,
) -> impl IntoElement {
    // 'Filter /' takes 63 px at the default size. Scale the text allowance, but keep
    // the padding and 1 px borders fixed and preserve the 72 px floor at smaller sizes.
    const PADDING: f32 = 4.;
    let minimum = px((65. * zoom + 2. * (PADDING + 1.)).max(72.));
    div()
        .id("list-filter-box")
        .w(px(if namespaces.is_some() { 340. } else { 240. }))
        .min_w(minimum)
        .flex_shrink(1000.)
        .overflow_hidden()
        .tooltip(list_tooltip(SharedString::new_static(hint)))
        .test_support()
        .child(
            h_flex()
                .gap_2()
                .child(
                    div().flex_1().min_w(minimum).child(
                        Input::new(filter)
                            .id("list-filter")
                            .aria_label(hint)
                            .small()
                            .px(px(PADDING))
                            .cleanable(true),
                    ),
                )
                .when_some(namespaces, |el, ns| el.child(namespace_button(ns))),
        )
}

fn namespace_button(namespaces: &[String]) -> impl IntoElement {
    // Sits after the filter in its box and is clipped first when the box is narrow, so a narrow
    // list beside an open detail still shows its filter.
    div().flex_shrink(10.).min_w_0().overflow_hidden().child(
        Button::new("list-namespace-filter")
            .xsmall()
            .outline()
            .label("Namespaces")
            .selected(!namespaces.is_empty())
            .tooltip(format!(
                "Filter by namespace · {}",
                super::workspace::namespace_summary(namespaces)
            ))
            .on_click(registry::on_click(registry::OpenNamespaceFilter)),
    )
}

fn escape_filter(
    filter: &Entity<InputState>,
    rows: &FocusHandle,
    window: &mut Window,
    cx: &mut App,
) {
    if filter.read(cx).value().is_empty() {
        window.focus(rows, cx);
    } else {
        // Emit the same Change event as typing so the list recomputes through its subscription.
        filter.update(cx, |input, cx| input.replace_all("", window, cx));
    }
}

/// The object a list has selected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selected {
    pub uid: Box<str>,
    pub name: String,
    pub namespace: Option<String>,
    pub resource_version: Box<str>,
}

/// A selection as it stood, to put back.
struct SelectionBefore {
    selected: Option<Selected>,
    revealed_revision: Option<Box<str>>,
    seen: Option<u64>,
    gone: bool,
}

pub enum ListEvent {
    /// The user selected an object (open its detail), or cleared the selection.
    Selected(Option<Selected>),
    /// The selected ReplicaSet was hidden by the old-revision filter.
    OldRevisionHidden,
    /// The selected object changed on the server: its resource version moved.
    SelectedChanged,
    /// The selected object is gone from a synced list (deleted).
    SelectedGone,
    /// The user changed the sort (`None`: back to the default order), to remember for the
    /// cluster and kind.
    SortChanged(Option<SortSpec>),
    /// The user changed whether old ReplicaSet revisions show on this cluster.
    ShowOldRevisionsChanged(bool),
    /// The columns' widths as last measured changed, to remember for the cluster and kind.
    WidthsChanged(SavedColumnWidths),
}

impl EventEmitter<ListEvent> for ResourceList {}

/// What a list remembers from the last time it was open.
#[derive(Debug, Clone, Default)]
pub struct Remembered {
    pub sort: Option<SortSpec>,
    pub widths: SavedColumnWidths,
    pub show_old_revisions: bool,
}

/// What the list is filtered and sorted by.
#[derive(Debug, Clone, Default)]
struct Query {
    namespaces: Vec<String>,
    text: String,
    sort: Option<SortSpec>,
    /// Only these objects, when the list was opened from a dashboard problem tile.
    only: Option<ObjectFilter>,
}

/// A fixed set of objects a list is narrowed to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectFilter {
    /// What the objects are, for the notice: `failing pods`.
    pub label: String,
    /// Who narrowed the list, for the notice.
    pub found_by: FoundBy,
    pub objects: Arc<CountedObjects>,
}

#[cfg(test)]
thread_local! {
    /// How many times this thread sorted a [`CountedObjects`]' namespaces.
    static NAMESPACE_SORTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Who narrowed a list to a fixed set of objects.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum FoundBy {
    /// A problem tile of the overview.
    #[default]
    Overview,
    /// A count of what is paused, held or protected, which is no problem.
    Held,
    /// A count of an External Secrets screen.
    ExternalSecrets,
    /// The Show Pods entry of a workload's row: the workload's name.
    Workload(String),
}

/// The objects a count was made of. An object is matched by UID, so one replaced under the same
/// name is not it; only an object that reported no UID is matched by name.
#[derive(Debug, Default)]
pub struct CountedObjects {
    uids: std::collections::HashSet<String>,
    /// `namespace/name`, or `name` when cluster-scoped. A Kubernetes name holds no `/`.
    without_uid: std::collections::HashSet<String>,
    /// Empty when no object is namespaced.
    namespaces: std::collections::HashSet<String>,
    /// `namespaces` in order, sorted once when first asked for after a change.
    sorted_namespaces: std::sync::OnceLock<Vec<String>>,
}

impl PartialEq for CountedObjects {
    fn eq(&self, other: &Self) -> bool {
        self.uids == other.uids
            && self.without_uid == other.without_uid
            && self.namespaces == other.namespaces
    }
}

impl Eq for CountedObjects {}

impl CountedObjects {
    pub fn insert(&mut self, namespace: Option<&str>, name: &str, uid: Option<&str>) {
        match uid.filter(|uid| !uid.is_empty()) {
            Some(uid) => {
                self.uids.insert(uid.to_owned());
            }
            None => {
                self.without_uid.insert(Self::key(namespace, name));
            }
        }
        if let Some(namespace) = namespace
            && !self.namespaces.contains(namespace)
        {
            self.namespaces.insert(namespace.to_owned());
            self.sorted_namespaces.take();
        }
    }

    pub fn len(&self) -> usize {
        self.uids.len() + self.without_uid.len()
    }

    /// Adds these objects, as `cluster`'s, to a filter over a cluster set.
    pub fn add_to(&self, cluster: &str, objects: &mut flint_core::combined::CombinedObjects) {
        objects.extend(
            cluster,
            self.uids.iter().cloned(),
            self.without_uid.iter().cloned(),
        );
    }

    fn matches(&self, namespace: Option<&str>, name: &str, uid: &str) -> bool {
        self.uids.contains(uid) || self.without_uid.contains(&Self::key(namespace, name))
    }

    /// The namespaces of the objects, sorted.
    pub fn namespaces(&self) -> &[String] {
        self.sorted_namespaces.get_or_init(|| {
            #[cfg(test)]
            NAMESPACE_SORTS.with(|sorts| sorts.set(sorts.get() + 1));
            let mut sorted: Vec<String> = self.namespaces.iter().cloned().collect();
            sorted.sort_unstable();
            sorted
        })
    }

    fn key(namespace: Option<&str>, name: &str) -> String {
        match namespace {
            Some(namespace) => format!("{namespace}/{name}"),
            None => name.to_owned(),
        }
    }
}

/// A list another view covers, or covered: it follows nothing then, but notes that something
/// changed.
#[derive(Default)]
struct Cover {
    covered: bool,
    /// Moves with each change noted while covered. A shown list's own changes do not count, so
    /// however busy it is, the first computation started since it was shown ends its loading.
    changes: u64,
    /// `changes` as the computation on screen started.
    taken_in: u64,
    /// The usage readings or the namespaces' sums changed meanwhile: nothing is computed until
    /// the newest are read ([`until_shown`]).
    source_owed: bool,
    /// The selected object changed meanwhile: its details fetch it once the list is shown.
    selected_changed: bool,
    waits: Waits,
}

/// What waits for a covered list to be shown again.
#[derive(Default)]
pub(in crate::ui) struct Waits(Vec<async_channel::Sender<()>>);

impl Waits {
    /// Ends once the list is shown.
    fn add(&mut self) -> async_channel::Receiver<()> {
        let (wake, shown) = async_channel::bounded(1);
        self.0.push(wake);
        shown
    }

    /// The list is shown.
    fn end(&mut self) {
        self.0.clear();
    }
}

/// Before reading what `list` shows besides its rows, which changed: waits while it is covered,
/// and has it hold its rows back until that is read. `false` once the list is gone.
pub(in crate::ui) async fn until_shown(list: &WeakEntity<ResourceList>, cx: &mut AsyncApp) -> bool {
    wait_while(list, cx, |list| {
        list.cover.covered.then(|| {
            list.note_change();
            list.cover.source_owed = true;
            list.cover.waits.add()
        })
    })
    .await
}

/// Waits as long as `covered` gives something to wait for. `false` once the list is gone.
async fn wait_while<T: 'static>(
    list: &WeakEntity<T>,
    cx: &mut AsyncApp,
    covered: impl Fn(&mut T) -> Option<async_channel::Receiver<()>>,
) -> bool {
    loop {
        match list.update(cx, |list, _| covered(list)) {
            Ok(Some(shown)) => {
                let _ = shown.recv().await;
            }
            Ok(None) => return true,
            Err(_) => return false,
        }
    }
}

/// Follows the usage readings of `cluster` for a list of `kind`, if that has any.
fn follow_usage(
    core: &CoreHandle,
    cluster: &ClusterId,
    kind: &KindId,
    cx: &Context<ResourceList>,
) -> Task<()> {
    match UsageSubject::of(kind) {
        Some(subject) => {
            let (core, cluster) = (core.clone(), cluster.clone());
            let mut updates = core.telemetry_updates_of([cluster.as_str()]);
            cx.spawn(async move |this, cx| {
                let mut last: Option<UsageSource> = None;
                while updates.changed().await {
                    // Most signals are about something else.
                    let telemetry = core.telemetry(&cluster);
                    let known = this.read_with(cx, |list, _| {
                        list.usage.source().is_of(subject, telemetry.as_ref())
                    });
                    if matches!(known, Ok(true)) {
                        continue;
                    }
                    if !until_shown(&this, cx).await {
                        break;
                    }
                    let telemetry = core.telemetry(&cluster);
                    // Adding up workloads walks every pod: not on the UI thread.
                    let previous = last.take();
                    let (source, previous) = cx
                        .background_spawn(async move {
                            let source =
                                UsageSource::after(subject, telemetry.as_ref(), previous.as_ref());
                            (source, previous)
                        })
                        .await;
                    drop(previous);
                    last = Some(source.clone());
                    #[cfg(test)]
                    let _ = this.update(cx, |list, _| list.costs.usage_reads += 1);
                    if this
                        .update(cx, |list, cx| list.set_usage_source(source, cx))
                        .is_err()
                    {
                        break;
                    }
                }
            })
        }
        None => Task::ready(()),
    }
}

/// How often a list did each kind of work.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::ui) struct Costs {
    /// Filter-and-sort jobs started.
    pub computes: usize,
    /// Times the usage readings were taken from the telemetry, adding pods up for workloads.
    pub usage_reads: usize,
    /// Times the namespaces' sums were added up.
    pub namespace_sums: usize,
    /// Redraws asked for so that ages count on.
    pub age_ticks: usize,
}

pub struct ResourceList {
    core: CoreHandle,
    cluster: ClusterId,
    kind: KindId,
    label: String,
    /// Whether the kind is namespaced, as discovery says: known before the first rows arrive.
    namespaced: bool,
    /// The newest snapshot from the subscription.
    latest: Arc<KindSnapshot>,
    /// The snapshot being drawn, and its rows in display order (indexes into `shown.rows`).
    /// Always replaced together, so an index never points into the wrong snapshot.
    shown: Arc<KindSnapshot>,
    /// The columns drawn: `shown`'s, then the usage columns while they show.
    shown_columns: Arc<[flint_core::Column]>,
    /// Some row of `shown` has a NodePool, so its column is drawn.
    node_pools: bool,
    rows: Arc<[u32]>,
    query: Query,
    problems: problems::ProblemFilter,
    show_wide: bool,
    show_old_revisions: bool,
    old_revisions: OldRevisions,
    /// The one old revision kept in view for a named open or an unapplied edit.
    revealed_revision: Option<Box<str>>,
    /// The open pane, checked before filtering out its old revision.
    revision_detail: Option<WeakEntity<DetailView>>,
    widths: ColumnWidths,
    /// The most a row's markers took beside its name, in characters, while these columns are
    /// shown.
    marker_chars: usize,
    /// What the drawn rows say of their problems, if they do ([`Self::find_why`]).
    why: Option<problems::RowFilter>,
    /// The widths last saved or reported to be: the newest measurement, not the grown ones.
    saved_widths: SavedColumnWidths,
    selected: Option<Selected>,
    /// The selected row's position in `rows`, if it is shown.
    selected_ix: Option<usize>,
    /// The selected object's details are drawn beside the list or in its place.
    details_shown: bool,
    /// The selected object disappeared from a synced list; reported once.
    selected_gone: bool,
    /// Scroll the selection into view once its position in the requested order is known.
    reveal_selected: bool,
    /// An object to select as soon as it is listed (`FLINT_VIEW`): namespace and name.
    pending_select: Option<(Option<String>, String)>,
    /// The pending object is waited for only until the first current snapshot (the resource
    /// switcher, Go Back), not for good (`FLINT_VIEW`).
    pending_once: bool,
    /// An object asked for ([`ResourceList::select_listed`]) that the list did not have: what
    /// the list says about it, until another selection.
    missing: Option<(Option<String>, String)>,
    /// The version of the snapshot the subscription started with. That one may be a watch's
    /// last publish from long ago (a kind viewed earlier keeps it), so an object is judged gone
    /// only on a snapshot published since.
    subscribed_version: u64,
    /// For a namespace-limited list, which list of each namespace the subscription started
    /// with: a merged list published since may still hold a namespace's old rows.
    subscribed_lanes: Option<Arc<flint_core::NamespaceLimit>>,
    /// The revision of the rows the pending object was last seen in (Go Back), if known: a
    /// list newer than that without it proves it gone, also one the subscription started with.
    pending_seen: Option<u64>,
    /// The revision of the newest rows the selected object was seen in ([`rows_revision`]),
    /// for Go Back.
    selected_seen: Option<u64>,
    /// The selection the last change replaced, for [`ResourceList::undo_selection`].
    selection_before: Option<SelectionBefore>,
    /// A loss of freshness is immediate. Even if recomputes coalesce across the
    /// outage, only a result at least this new may clear the warning.
    pending_sync: Option<Arc<KindSnapshot>>,
    computing: bool,
    /// Something changed while a computation ran: run again when it ends.
    dirty: bool,
    /// What the list did not follow while another view covered it.
    cover: Cover,
    /// Whether the ages were drawn since they last counted on. A narrow window can show the
    /// details in the list's place.
    drawn_since_tick: bool,
    /// Down left the filter while its rows were being computed: select the first row in this
    /// window once they are current, if the rows still have focus.
    select_first_in: Option<AnyWindowHandle>,
    /// Go Back set the filter's text: rows computed for any other text are dropped, not drawn,
    /// until rows for it arrive ([`ResourceList::restore_filter`]).
    restoring_filter: bool,
    /// The text the rows drawn were computed for; `query.text` runs ahead of it while typing.
    rows_text: String,
    /// The namespaces the rows drawn were computed for; the selection runs ahead of it.
    rows_namespaces: Vec<String>,
    /// The selected object, when the rows drawn exist without it: the filters exclude it.
    hidden_selected: Option<Box<str>>,
    /// The namespace selection or the narrowing (`only`) changed: the next measurement starts the column widths
    /// over, so they fit the rows now shown. Live updates under the same filters only grow them.
    remeasure: bool,
    /// The last column measurement, reused while only the filter text changes.
    measured: Option<list_model::MeasuredWidths>,
    /// Rows of the shown snapshot in the selected namespaces (all rows with no filter), which
    /// the count is out of.
    scoped: usize,
    /// Namespace and text matches before Problems, excluding revisions hidden by default.
    filter_matches: usize,
    scroll: UniformListScrollHandle,
    /// The sideways scroll of the table, when its columns are wider than the pane.
    hscroll: ScrollHandle,
    /// The columns drawn this frame and their widths, computed once in `render` for the header
    /// and every row.
    drawn: Vec<(usize, f32)>,
    width_probe: WidthProbe,
    /// The pane width this frame was laid out for, at the default text size.
    laid_out_width: Option<f32>,
    /// How much bigger than the default the text was last drawn ([`text_size::zoom`]).
    zoom: f32,
    /// Whether the rows on screen were computed for exactly one namespace. A newly chosen scope
    /// does not count until its rows arrive: the old ones may still span several namespaces.
    rows_in_one_namespace: bool,
    /// Whether the last recompute applied the sort: its column was drawn then. When that
    /// changes with the layout (Wide toggled, the pane resized), the rows are sorted again.
    sort_drawn: bool,
    /// Whether the rows on screen were installed sorted, to reveal the selection when that flips.
    installed_sorted: bool,
    /// Tests: each filter-and-sort job waits for a permit from here before it finishes
    /// ([`ResourceList::hold_computes`]).
    #[cfg(test)]
    compute_gate: Option<async_channel::Receiver<()>>,
    /// Tests: how many filter-and-sort jobs have come back (applied or dropped).
    #[cfg(test)]
    computes_done: usize,
    /// Tests: what the list cost so far, for what a covered one costs.
    #[cfg(test)]
    pub(in crate::ui) costs: Costs,
    focus: FocusHandle,
    filter: Entity<InputState>,
    /// A row's context menu (UP-47), and the one now open.
    row_menus: RowMenus<String>,
    _watch: Task<()>,
    _compute: Task<()>,
    _tick: Task<()>,
    /// CPU and memory columns, for pods and nodes.
    usage: ListUsage,
    pub(in crate::ui) usage_interest: super::list_usage::UsageInterest,
    /// Keeps following telemetry while covered, without requesting a poll.
    _usage: Task<()>,
    namespace_summary: Arc<NamespaceSummary>,
    shown_namespace_summary: Arc<NamespaceSummary>,
    _namespace_watch: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl ResourceList {
    /// A list of `entry`'s kind on `cluster`, filtered to `namespaces`, with the sort and column
    /// widths remembered for the cluster and kind, if any.
    pub fn new(
        core: CoreHandle,
        cluster: ClusterId,
        entry: &NavEntry,
        namespaces: Vec<String>,
        remembered: Remembered,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let kind = entry.id.clone();
        let mut subscription = core.subscribe(&cluster, &kind);
        let latest = subscription.peek();
        let subscribed_version = latest.version;
        let subscribed_lanes = latest.limited_to.clone();
        let watch = cx.spawn(async move |this, cx| {
            while subscription.changed().await {
                let snapshot = subscription.latest();
                if this
                    .update(cx, |list, cx| list.set_snapshot(snapshot, cx))
                    .is_err()
                {
                    break;
                }
            }
        });
        let follow_usage = follow_usage(&core, &cluster, &kind, cx);
        // Ages keep counting: redraw the rows in view once a second, for kinds that show ages
        // or times and only while the window is in front.
        let tick = cx.spawn_in(window, async move |this, cx| {
            let covered = |list: &mut Self| list.cover.covered.then(|| list.cover.waits.add());
            while wait_while(&this, cx, covered).await {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let alive = this.update_in(cx, |list, window, cx| {
                    if std::mem::take(&mut list.drawn_since_tick)
                        && window.is_window_active()
                        && !list.cover.covered
                        && !list.rows.is_empty()
                        && list_model::has_ticking_columns(&list.shown_columns)
                    {
                        #[cfg(test)]
                        {
                            list.costs.age_ticks += 1;
                        }
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        });
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder(FILTER_PLACEHOLDER));
        let on_filter = cx.subscribe_in(&filter, window, |this, input, event, _, cx| {
            if let InputEvent::Change = event {
                this.query.text = input.read(cx).value().to_string();
                this.select_first_in = None;
                this.recompute(cx);
            }
        });
        let Remembered {
            sort,
            widths,
            show_old_revisions,
        } = remembered;
        let show_old_revisions =
            show_old_revisions && kind.as_str() == list_model::OLD_REVISION_KIND;
        let mut usage = ListUsage::reserving(&kind, &widths);
        let shown_columns = usage.columns_for(&latest.columns);
        let namespace_watch = if kind == KindId::namespaces() {
            list_namespaces::follow(&core, &cluster, cx)
        } else {
            Task::ready(())
        };
        let mut list = ResourceList {
            core,
            cluster,
            kind,
            label: entry.label.clone(),
            namespaced: entry.namespaced,
            marker_chars: 0,
            why: None,
            widths: ColumnWidths::seeded(widths.clone(), &shown_columns),
            shown_columns,
            node_pools: list_model::fills_node_pools(
                &latest.columns,
                latest.rows.iter().map(|row| &**row),
            ),
            shown: latest.clone(),
            latest,
            rows: Arc::from(Vec::new()),
            query: Query {
                namespaces,
                sort,
                ..Default::default()
            },
            problems: Default::default(),
            show_wide: false,
            show_old_revisions,
            old_revisions: OldRevisions::default(),
            revealed_revision: None,
            revision_detail: None,
            saved_widths: widths,
            selected: None,
            selected_ix: None,
            details_shown: true,
            selected_gone: false,
            reveal_selected: false,
            pending_select: None,
            pending_once: false,
            missing: None,
            subscribed_version,
            subscribed_lanes,
            pending_seen: None,
            selected_seen: None,
            selection_before: None,
            pending_sync: None,
            computing: false,
            dirty: false,
            cover: Cover::default(),
            drawn_since_tick: false,
            select_first_in: None,
            restoring_filter: false,
            rows_text: String::new(),
            rows_namespaces: Vec::new(),
            hidden_selected: None,
            remeasure: false,
            measured: None,
            scoped: 0,
            filter_matches: 0,
            scroll: UniformListScrollHandle::new(),
            hscroll: ScrollHandle::new(),
            drawn: Vec::new(),
            width_probe: WidthProbe::default(),
            laid_out_width: None,
            zoom: 1.,
            rows_in_one_namespace: false,
            sort_drawn: false,
            installed_sorted: false,
            #[cfg(test)]
            compute_gate: None,
            #[cfg(test)]
            computes_done: 0,
            #[cfg(test)]
            costs: Costs::default(),
            focus: cx.focus_handle(),
            filter,
            row_menus: RowMenus::default(),
            _watch: watch,
            _compute: Task::ready(()),
            _tick: tick,
            usage,
            usage_interest: Default::default(),
            _usage: follow_usage,
            namespace_summary: Arc::default(),
            shown_namespace_summary: Arc::default(),
            _namespace_watch: namespace_watch,
            _subscriptions: vec![on_filter],
        };
        list.recompute(cx);
        list
    }

    pub fn kind(&self) -> &KindId {
        &self.kind
    }

    /// Whether the kind is namespaced (known before any rows are listed).
    pub fn namespaced(&self) -> bool {
        self.namespaced
    }

    pub fn cluster(&self) -> &str {
        &self.cluster
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    /// Whether an object opened by name waits for its row ([`ResourceList::select_listed`]),
    /// or the list says it is missing: either way, not the bare list.
    /// The object an open by name still waits for.
    pub fn pending_object(&self) -> Option<&(Option<String>, String)> {
        self.pending_select.as_ref()
    }

    pub fn picking(&self) -> bool {
        self.pending_select.is_some() || self.missing.is_some()
    }

    pub fn focus_handle(&self) -> &FocusHandle {
        &self.focus
    }

    /// Gives each row a context menu built by `menu`; right-clicking a row selects it first.
    pub fn set_row_menu(&mut self, menu: RowMenu) {
        self.row_menus.set_builder(menu);
    }

    /// Opens the row menu of `uid` at `position`, replacing one already open.
    fn show_row_menu(
        &mut self,
        uid: String,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        row_menu::show_row_menu(self, uid, position, window, cx);
    }

    /// A right-press on the row `uid`, after its selection was asked for.
    #[cfg(test)]
    pub(in crate::ui) fn press_row_menu(
        &mut self,
        uid: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_row_menu(uid.to_owned(), Point::default(), window, cx);
    }

    /// Whether the selected row is listed and rows have a menu: what [`ShowRowMenu`] needs.
    ///
    /// [`ShowRowMenu`]: super::registry::ShowRowMenu
    pub(in crate::ui) fn can_show_row_menu(&self) -> bool {
        self.row_menus.has_builder()
            && self
                .selected
                .as_ref()
                .is_some_and(|s| self.position_of(&s.uid).is_some())
    }

    /// Where the selected row's menu opens from the keyboard: just under the row's first cells,
    /// in the part of the table that is shown.
    fn selected_row_menu_position(&self) -> Option<Point<Pixels>> {
        let ix = self.position_of(&self.selected.as_ref()?.uid)?;
        let rows = self.scroll.0.borrow().base_handle.clone();
        Some(row_menu_anchor(
            self.hscroll.bounds(),
            rows.bounds(),
            rows.offset().y,
            ix,
            px(self.row_height() * self.zoom),
        ))
    }

    /// What the rows say of their problems, each on a line of its own: with Problems on, or when
    /// a problem count opened the list. It depends on nothing that changes by itself, so that no
    /// row moves under the pointer when a problem comes or goes.
    fn find_why(&self) -> Option<problems::RowFilter> {
        let counted = self
            .query
            .only
            .as_ref()
            .is_some_and(|only| only.found_by == FoundBy::Overview);
        (counted || self.problems.is_on())
            .then(|| self.problems.known(&self.kind, &self.cluster))
            .flatten()
    }

    fn row_height(&self) -> f32 {
        problems::row_height(self.why.is_some())
    }

    /// Why the selected row is shown, in full, when the rows say it.
    fn selected_reason(&self, theme: &Theme) -> Option<AnyElement> {
        let why = self.why.as_ref()?;
        let at = self.position_of(&self.selected.as_ref()?.uid)?;
        let row = &self.shown.rows[self.rows[at] as usize];
        Some(problems::reason_note(&row.name, &why.reason(row), theme))
    }

    pub(in crate::ui) fn has_open_row_menu(&self) -> bool {
        self.row_menus.is_open()
    }

    /// The namespaces the drawn list fell back to, when the account cannot list all of them.
    pub fn limited_to(&self) -> Option<&flint_core::NamespaceLimit> {
        self.shown.limited_to.as_deref()
    }

    /// The snapshot being drawn and how many of its rows pass the filters, for tests.
    #[cfg(test)]
    pub fn shown(&self) -> (&Arc<KindSnapshot>, usize) {
        (&self.shown, self.rows.len())
    }

    /// Holds every filter-and-sort job started from now on until the test sends a permit on the
    /// returned sender, one job per permit, so a test can act while a job is pending.
    #[cfg(test)]
    pub fn hold_computes(&mut self) -> async_channel::Sender<()> {
        let (permits, gate) = async_channel::unbounded();
        self.compute_gate = Some(gate);
        permits
    }

    /// How many filter-and-sort jobs have come back, applied or dropped, for tests.
    #[cfg(test)]
    pub fn computes_done(&self) -> usize {
        self.computes_done
    }

    /// Drops the core subscription, so a test can feed snapshots by hand.
    #[cfg(test)]
    pub fn stop_watching(&mut self) {
        self._watch = Task::ready(());
        self._namespace_watch = Task::ready(());
    }

    /// Follows the namespaces' sums anew, as a list just opened does.
    #[cfg(test)]
    fn follow_namespaces_again(&mut self, cx: &Context<Self>) {
        self._namespace_watch = list_namespaces::follow(&self.core, &self.cluster, cx);
    }

    /// Follows the usage readings anew, as a list just opened does.
    #[cfg(test)]
    fn follow_usage_again(&mut self, cx: &Context<Self>) {
        self._usage = follow_usage(&self.core, &self.cluster, &self.kind, cx);
    }

    /// Narrows the list to `only`, or shows every object again with `None`.
    pub fn show_only(&mut self, only: Option<ObjectFilter>, cx: &mut Context<Self>) {
        if self.query.only != only {
            self.query.only = only;
            self.remeasure = true;
            self.recompute(cx);
            cx.notify();
        }
    }

    /// Narrows the list to the objects a count counted, and takes off what would hide some of
    /// them: the search text and the Problems toggle, whatever the list was left with.
    pub fn show_counted(
        &mut self,
        counted: ObjectFilter,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.query.text.is_empty() {
            self.query.text.clear();
            self.filter
                .update(cx, |input, cx| input.replace_all("", window, cx));
            self.recompute(cx);
        }
        if self.problems.is_on() {
            self.problems.toggle();
            self.recompute(cx);
        }
        self.show_only(Some(counted), cx);
        cx.notify();
    }

    /// What the list is narrowed to, if anything.
    #[cfg(test)]
    pub fn only(&self) -> Option<&ObjectFilter> {
        self.query.only.as_ref()
    }

    /// The namespaces shown: a narrowed list covers its objects, whatever the picker holds.
    fn scope(&self) -> &[String] {
        match &self.query.only {
            Some(only) => only.objects.namespaces(),
            None => &self.query.namespaces,
        }
    }

    pub fn set_namespaces(&mut self, namespaces: Vec<String>, cx: &mut Context<Self>) {
        if self.query.namespaces != namespaces {
            self.query.namespaces = namespaces;
            // Choosing namespaces asks for those, so the narrowing ends.
            self.query.only = None;
            self.remeasure = true;
            self.recompute(cx);
        }
    }

    /// The badge, row tone and automation must agree while a newer view is computing.
    fn sync_snapshot(&self) -> &KindSnapshot {
        self.pending_sync.as_deref().unwrap_or(&self.shown)
    }

    fn displayed_sync(&self) -> &SyncState {
        &self.sync_snapshot().state
    }

    /// Feeds a snapshot in, as the subscription does. Tests use it to draw synthetic rows.
    pub fn set_snapshot(&mut self, snapshot: Arc<KindSnapshot>, cx: &mut Context<Self>) {
        let state_changed = !snapshot.state.is_current()
            && (*self.displayed_sync() != snapshot.state
                || self.sync_snapshot().limited_to != snapshot.limited_to);
        if !snapshot.state.is_current() {
            self.pending_sync = Some(snapshot.clone());
        }
        self.latest = snapshot;
        if let Some((namespace, name)) = self.pending_select.take() {
            if find_row(&self.latest, namespace.as_deref(), &name).is_some() {
                self.select_named(namespace.as_deref(), &name, cx);
            } else if self.pending_once
                && self.latest.state.is_current()
                && self.listed_since_subscribed(namespace.as_deref())
            {
                // Listed in full since the list opened, and not there: it is gone. Stop
                // waiting, so an object made later with the name is not selected out of the
                // blue.
                self.missing = Some((namespace, name));
                cx.notify();
            } else {
                self.pending_select = Some((namespace, name));
            }
        }
        // Show a warning immediately. Recovery follows the rows.
        self.recompute(cx);
        if state_changed {
            cx.notify();
        }
    }

    /// The columns of the list as it would draw them, and the width in characters each takes.
    #[cfg(test)]
    pub(in crate::ui) fn column_chars(&self) -> Vec<(String, usize)> {
        self.shown_columns
            .iter()
            .enumerate()
            .map(|(i, column)| (column.name.to_string(), self.widths.chars(i, column)))
            .collect()
    }

    /// Sets usage for a test, and stops following the feed so that it cannot replace it.
    #[cfg(test)]
    pub(in crate::ui) fn pin_usage_source(&mut self, source: UsageSource, cx: &mut Context<Self>) {
        self._usage = Task::ready(());
        self.set_usage_source(source, cx);
    }

    /// Takes the Settings thresholds in force for the list's cluster: where its usage bars turn
    /// to a warning.
    pub(in crate::ui) fn set_thresholds(
        &mut self,
        thresholds: flint_core::thresholds::Thresholds,
        cx: &mut Context<Self>,
    ) {
        if self.usage.set_thresholds(thresholds) {
            cx.notify();
        }
    }

    /// Takes the metrics poll's newest state.
    fn set_usage_source(&mut self, source: UsageSource, cx: &mut Context<Self>) {
        let generation = self.usage.generation();
        if !self.usage.set_source(source) {
            self.source_read(cx);
            return;
        }
        self.cover.source_owed = false;
        // The readings are no longer valid: they go now, not when the next compute lands.
        if self.usage.generation() != generation {
            self.shown_columns = self.usage.columns_for(&self.shown.columns);
            self.drawn = self.layout(self.laid_out_width);
        }
        self.recompute(cx);
        cx.notify();
    }

    pub(super) fn set_namespace_summary(
        &mut self,
        summary: NamespaceSummary,
        cx: &mut Context<Self>,
    ) {
        if *self.namespace_summary != summary {
            self.namespace_summary = Arc::new(summary);
            self.cover.source_owed = false;
            self.recompute(cx);
        } else {
            self.source_read(cx);
        }
    }

    /// The newest readings are in, changed or not: a list that waited for them computes.
    fn source_read(&mut self, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.cover.source_owed) {
            self.recompute(cx);
        }
    }

    /// Whether the list is where the person can see it, as far as the workspace said.
    pub(in crate::ui) fn is_shown(&self) -> bool {
        !self.cover.covered
    }

    /// Sets whether another view covers the list. Covered, it filters, sorts and adds up nothing;
    /// shown again, it computes once, over the newest rows and readings, if anything changed.
    pub(in crate::ui) fn set_shown(&mut self, shown: bool, cx: &mut Context<Self>) {
        self.cover.covered = !shown;
        if !shown {
            // A computation still running may never land.
            self.follow_latest(cx);
            return;
        }
        self.cover.waits.end();
        if std::mem::take(&mut self.cover.selected_changed) {
            cx.emit(ListEvent::SelectedChanged);
        }
        if self.is_stale() {
            self.recompute(cx);
        }
    }

    /// Follows the selection of a covered list in the newest rows, as no computation does: its
    /// details may not show again as those of an object that is gone, or that Problems hides.
    fn follow_latest(&mut self, cx: &mut Context<Self>) {
        self.follow_selected(&self.latest.clone(), cx);
        self.reconcile_problem_selection(cx);
    }

    /// Whether something changed while the list was covered that no computation has taken in
    /// since. It has no row then, so nothing reads, draws or acts on an old one, and says that it
    /// is loading.
    pub(super) fn is_stale(&self) -> bool {
        self.cover.changes != self.cover.taken_in
    }

    /// Notes a change that a covered list does not follow.
    fn note_change(&mut self) {
        self.cover.changes += 1;
        self.rows = Arc::from(Vec::new());
        self.selected_ix = None;
        self.hidden_selected = None;
    }

    fn namespace_cell(&self, role: ColumnRole, row: &Row) -> Option<NamespaceCell> {
        role.is_namespace_aggregate()
            .then(|| NamespaceCell::of(role, self.shown_namespace_summary.row(&row.name)))
            .flatten()
    }

    /// The text of the cell at `col` for the row at `row_ix` of the snapshot drawn.
    pub(super) fn shown_cell(&self, row_ix: usize, col: usize, now: i64) -> SharedString {
        let role = self.shown_columns[col].role;
        let row = &self.shown.rows[row_ix];
        self.namespace_cell(role, row)
            .map(|cell| cell.text)
            .or_else(|| self.usage.cell(role, row_ix))
            .map_or_else(|| cell_text(row, col, now), SharedString::from)
    }

    /// Selects the object with `name` in `namespace` as soon as it is listed, as a click would.
    /// For `FLINT_VIEW`.
    pub fn select_when_listed(
        &mut self,
        namespace: Option<String>,
        name: String,
        cx: &mut Context<Self>,
    ) {
        self.pending_once = false;
        self.missing = None;
        self.pending_select = Some((namespace, name));
        let latest = self.latest.clone();
        self.set_snapshot(latest, cx);
    }

    /// Selects the object with `name` in `namespace` once the list is current, as a click
    /// would: the resource switcher and Go Back. The selection shown before is cleared at once;
    /// if the first current list lacks the object, the list says it no longer exists and stops
    /// waiting.
    ///
    /// `seen`: the revision of the rows it was last seen in ([`ResourceList::selected_seen`]),
    /// when known (Go Back): rows newer than that without it prove it gone, even if they are
    /// the rows the list subscribed with.
    pub fn select_listed(
        &mut self,
        namespace: Option<String>,
        name: String,
        seen: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        if self
            .selected
            .as_ref()
            .is_some_and(|s| s.namespace != namespace || s.name != name)
        {
            self.clear_selection(cx);
        }
        self.missing = None;
        self.pending_once = true;
        self.pending_seen = seen;
        self.pending_select = Some((namespace, name));
        let latest = self.latest.clone();
        self.set_snapshot(latest, cx);
    }

    /// Whether the newest snapshot lists `namespace` (or the whole kind) anew since the list
    /// subscribed, so an object missing from it is gone. A namespace-limited list is merged
    /// from one list per namespace, and may be published again from a namespace's old rows:
    /// that namespace's own list must be newer.
    fn listed_since_subscribed(&self, namespace: Option<&str>) -> bool {
        if let Some(seen) = self.pending_seen {
            return rows_revision(&self.latest, namespace).is_some_and(|now| now > seen);
        }
        if self.latest.version <= self.subscribed_version {
            return false;
        }
        let (Some(limit), Some(namespace)) = (&self.latest.limited_to, namespace) else {
            return true;
        };
        let Some(now) = limit.revision_of(namespace) else {
            // Not a namespace this list covers: it cannot tell.
            return false;
        };
        let then = self
            .subscribed_lanes
            .as_ref()
            .and_then(|l| l.revision_of(namespace))
            .unwrap_or(0);
        now > then
    }

    /// What the list says about an object asked for that it does not have.
    pub(in crate::ui) fn missing_text(&self) -> Option<String> {
        let (namespace, name) = self.missing.as_ref()?;
        Some(match namespace {
            Some(ns) => format!("{name} no longer exists in {ns}."),
            None => format!("{name} no longer exists."),
        })
    }

    /// The revision of the newest rows the selected object was seen in, for Go Back.
    pub(in crate::ui) fn selected_seen(&self) -> Option<u64> {
        self.selected.as_ref().and(self.selected_seen)
    }

    fn select_named(&mut self, namespace: Option<&str>, name: &str, cx: &mut Context<Self>) {
        let Some(row) = find_row(&self.latest, namespace, name) else {
            return;
        };
        self.missing = None;
        let row = Arc::clone(&self.latest.rows[row]);
        if self.problems.hides(&self.kind, &self.cluster, &row) {
            // Named from outside the list: a row the filter hides is not a target.
            self.clear_selection(cx);
            self.problems.note_hidden_pick(&row.name);
            cx.notify();
            return;
        }
        self.problems.clear_hidden_pick();
        self.selection_before = Some(self.selection_now());
        self.selected_seen = rows_revision(&self.latest, namespace);
        self.revealed_revision = (self.revealed_revision.as_deref() == Some(&row.uid)
            || self.old_revision_hidden(&self.latest, &row))
        .then(|| row.uid.clone());
        self.selected = Some(Selected {
            uid: row.uid.clone(),
            name: row.name.to_string(),
            namespace: row.namespace.as_deref().map(str::to_owned),
            resource_version: row.resource_version.clone(),
        });
        self.selected_ix = self.position_of(&row.uid);
        self.selected_gone = false;
        self.reveal_selected = true;
        cx.emit(ListEvent::Selected(self.selected.clone()));
        self.recompute(cx);
    }

    /// Starts a filter-and-sort over the newest snapshot, unless one is running; then it runs
    /// again when that one ends, so bursts of changes coalesce into one recompute at a time.
    fn recompute(&mut self, cx: &mut Context<Self>) {
        if self.cover.covered {
            self.note_change();
            self.follow_latest(cx);
            return;
        }
        // It would take in readings from before the list was covered: the newest are on their way.
        if self.cover.source_owed {
            return;
        }
        if self.computing {
            self.dirty = true;
            return;
        }
        self.computing = true;
        self.dirty = false;
        #[cfg(test)]
        {
            self.costs.computes += 1;
        }
        let changes = self.cover.changes;
        let snapshot = self.latest.clone();
        let revision_columns = OldRevisionColumns::for_list(self.kind.as_str(), &snapshot.columns);
        let revealed_revision = self.revealed_revision.clone();
        let reveal = revealed_revision.as_ref().and_then(|uid| {
            let columns = revision_columns?;
            let selected = self.selected.as_ref()?;
            find_row(&snapshot, selected.namespace.as_deref(), &selected.name)
                .filter(|&i| snapshot.rows[i].uid == *uid && columns.is_old(&snapshot.rows[i]))
                .map(|i| i as u32)
        });
        let columns = self.usage.columns_for(&snapshot.columns);
        let usage_source = self.usage.source().clone();
        let usage_revision = self.usage.source_revision();
        let cached_usage = self.usage.reuse(&self.shown, &snapshot);
        let namespace_summary = self.namespace_summary.clone();
        let namespaces_list = self.kind == KindId::namespaces();
        let usage_generation = self.usage.generation();
        // What the drawn columns hold: a failed read says nothing of it, whatever else the job
        // was started for.
        let widths_before = self.usage.widths();
        let job_text = self.query.text.clone();
        let namespaces = self.scope().to_vec();
        let job_sort = list_model::resolve_sort(
            &columns,
            self.query.sort.as_ref(),
            &self.sortable_in(&columns),
        );
        // The core sorts by the cells rows hold. The computed columns are sorted below.
        let query = ViewQuery {
            namespaces: namespaces.clone(),
            // With a revealed row, apply the text filter below so it can admit that row too.
            text: if reveal.is_some() {
                String::new()
            } else {
                job_text.clone()
            },
            sort: job_sort.filter(|sort| {
                sort.column < snapshot.columns.len()
                    && !columns[sort.column].role.is_namespace_aggregate()
            }),
        };
        self.sort_drawn = job_sort.is_some();
        let job_columns = columns.clone();
        let view = self.core.compute_view(snapshot.clone(), query);
        let selected_uid = self.selected.as_ref().map(|s| s.uid.clone());
        let restart = std::mem::take(&mut self.remeasure);
        let one_namespace = namespaces.len() == 1;
        let job_namespaces = namespaces.clone();
        let job_snapshot = snapshot.clone();
        let only = self.query.only.as_ref().map(|only| only.objects.clone());
        let job_only = only.clone();
        let job_measured = self.measured.clone();
        let job_problems = self.problems.row_filter(&self.kind, &self.cluster);
        let show_old_revisions = self.show_old_revisions;
        let searching = !job_text.trim().is_empty();
        let search_revealed = (searching && reveal.is_some()).then(|| job_text.clone());
        #[cfg(test)]
        let gate = self.compute_gate.clone();
        let job = cx.background_spawn(async move {
            #[cfg(test)]
            if let Some(gate) = gate {
                let _ = gate.recv().await;
            }
            let rows = view.await;
            let rows = if let Some(text) = search_revealed {
                let matches = flint_core::view::text_filter(&job_snapshot, &text, unix_now());
                rows.iter()
                    .copied()
                    .filter(|&i| reveal == Some(i) || matches(&job_snapshot.rows[i as usize]))
                    .collect()
            } else {
                rows
            };
            let filter_matches = match revision_columns {
                Some(columns) if !show_old_revisions => rows
                    .iter()
                    .filter(|&&i| !columns.is_old(&job_snapshot.rows[i as usize]))
                    .count(),
                _ => rows.len(),
            };
            let rows: Arc<[u32]> = match &job_only {
                Some(objects) => rows
                    .iter()
                    .copied()
                    .filter(|&i| {
                        let row = &job_snapshot.rows[i as usize];
                        objects.matches(row.namespace.as_deref(), &row.name, &row.uid)
                    })
                    .collect(),
                None => rows,
            };
            let rows: Arc<[u32]> = match &job_problems {
                Some(filter) => rows
                    .iter()
                    .copied()
                    .filter(|&i| filter.keeps(&job_snapshot.rows[i as usize]))
                    .collect(),
                None => rows,
            };
            let (rows, old_revisions) = if let Some(columns) = revision_columns {
                columns.filter(
                    &job_snapshot,
                    rows,
                    &namespaces,
                    show_old_revisions,
                    searching,
                    reveal,
                )
            } else {
                (rows, OldRevisions::default())
            };
            let awaiting = job_problems.as_ref().map_or(0, |filter| {
                rows.iter()
                    .filter(|&&i| filter.awaits_check(&job_snapshot.rows[i as usize]))
                    .count()
            });
            let usage =
                cached_usage.unwrap_or_else(|| Arc::new(usage_source.values(&job_snapshot.rows)));
            let rows = job_sort
                .and_then(|sort| {
                    let role = job_columns[sort.column].role;
                    if role.is_namespace_aggregate() {
                        Some(list_namespaces::sorted(
                            &rows,
                            &job_snapshot.rows,
                            &namespace_summary,
                            role,
                            sort.descending,
                        ))
                    } else {
                        usage.sorted(&rows, role, sort.descending)
                    }
                })
                .unwrap_or(rows);
            let (mut widths, measured_now) = list_model::measured_widths(
                job_measured.as_ref(),
                &job_snapshot,
                &namespaces,
                restart,
                || {
                    let measured = list_model::rows_to_measure(&job_snapshot, &namespaces);
                    list_model::measure_columns(&job_snapshot, &measured, unix_now())
                },
            );
            if namespaces_list {
                list_namespaces::fit_widths(
                    &mut widths,
                    &job_columns,
                    &job_snapshot.rows,
                    &namespace_summary,
                );
            } else {
                let usage_widths = usage.widths().after(widths_before);
                list_usage::fit_widths(&mut widths, &job_columns, usage_widths);
            }
            let secrets = is_secret_list(job_snapshot.kind.as_str());
            let marks = job_snapshot
                .rows
                .iter()
                .map(|r| list_model::marker_chars(r, secrets));
            let marker_chars = marks.max().unwrap_or(0);
            let scoped = list_model::rows_in_namespaces(&job_snapshot, &namespaces);
            let position = selected_uid.as_ref().and_then(|uid| {
                rows.iter()
                    .position(|&i| job_snapshot.rows[i as usize].uid == *uid)
            });
            (
                (rows, old_revisions, filter_matches),
                (widths, marker_chars),
                scoped,
                selected_uid,
                position,
                usage,
                awaiting,
                measured_now,
                namespace_summary,
            )
        });
        self._compute = cx.spawn(async move |this, cx| {
            let (
                rows,
                widths,
                scoped,
                uid,
                position,
                usage,
                awaiting,
                measured_now,
                namespace_summary,
            ) = job.await;
            let (rows, old_revisions, filter_matches) = rows;
            let (widths, marker_chars) = widths;
            let select_first = this.update(cx, |list, cx| {
                list.computing = false;
                #[cfg(test)]
                {
                    list.computes_done += 1;
                }
                // Started before the list was covered, and older than what came then.
                if changes != list.cover.changes {
                    list.remeasure |= restart;
                    list.recompute(cx);
                    return None;
                }
                // Sorted for a layout that has changed since (Wide toggled, the pane resized, the
                // sort clicked): drawing these rows under the new header would show one order
                // with the other's arrow. Sort again for the layout now.
                let now = list_model::resolve_sort(
                    &columns,
                    list.query.sort.as_ref(),
                    &list.sortable_in(&columns),
                );
                let only_now = list.query.only.as_ref().map(|only| &only.objects);
                if now != job_sort
                    || usage_generation != list.usage.generation()
                    || only_now != only.as_ref()
                    || revealed_revision != list.revealed_revision
                    || (list.restoring_filter && job_text != list.query.text)
                    || (revision_columns.is_some()
                        && (show_old_revisions != list.show_old_revisions
                            || (!show_old_revisions && job_text != list.query.text)))
                {
                    list.remeasure |= restart;
                    list.recompute(cx);
                    return None;
                }
                if list.reconcile_revision_selection(&snapshot, cx) {
                    // Keep the currently highlighted row while recomputing with its reveal.
                    list.remeasure |= restart;
                    list.recompute(cx);
                    return None;
                }
                list.cover.taken_in = changes;
                list.restoring_filter = false;
                list.rows_text = job_text;
                list.rows_namespaces = job_namespaces;
                list.measured = Some(measured_now);
                list.widths.update(&columns, &widths, restart);
                list.marker_chars = if restart {
                    marker_chars
                } else {
                    list.marker_chars.max(marker_chars)
                };
                for (i, column) in columns.iter().enumerate() {
                    if list_usage::is_usage(column.role) {
                        let chars = list.widths.chars(i, column);
                        list.usage.note_drawn(column.role, chars);
                    }
                }
                list.scoped = scoped;
                list.filter_matches = filter_matches;
                list.old_revisions = old_revisions;
                list.remember_widths(&columns, &widths, cx);
                list.rows_in_one_namespace = one_namespace;
                list.usage.set_values(usage_revision, usage);
                list.shown_namespace_summary = namespace_summary;
                list.problems.set_awaiting(awaiting);
                list.apply(snapshot, rows, uid, position, job_sort.is_some(), cx);
                if list.dirty {
                    list.recompute(cx);
                }
                // Only rows that match the filter now may be selected.
                if list.computing {
                    None
                } else {
                    list.select_first_in.take()
                }
            });
            if let Ok(Some(window)) = select_first {
                let _ = window.update(cx, |_, window, cx| {
                    let _ = this.update(cx, |list, cx| {
                        if list.focus.is_focused(window) {
                            list.select_first_if_none(window, cx);
                        }
                    });
                });
            }
        });
    }

    /// Reports the newest measurement of `columns` to be remembered, when rows were measured and
    /// it differs from the last one. Usage columns whose first poll is pending keep the width
    /// they had: nothing was measured for them.
    fn remember_widths(
        &mut self,
        columns: &[flint_core::Column],
        measured: &[usize],
        cx: &mut Context<Self>,
    ) {
        if self.scoped == 0 {
            return;
        }
        let mut now = ColumnWidths::to_saved(columns, measured);
        if *self.usage.source() == UsageSource::Hidden {
            for column in columns.iter().filter(|c| list_usage::is_usage(c.role)) {
                let key = column.key();
                if let Some(&before) = self.saved_widths.get(&key) {
                    now.insert(key, before);
                }
            }
        }
        if now != self.saved_widths {
            self.saved_widths = now.clone();
            cx.emit(ListEvent::WidthsChanged(now));
        }
    }

    fn apply(
        &mut self,
        snapshot: Arc<KindSnapshot>,
        rows: Arc<[u32]>,
        uid: Option<Box<str>>,
        position: Option<usize>,
        sorted: bool,
        cx: &mut Context<Self>,
    ) {
        // The sort turning on or off moves the selected row: show it where this result put it.
        if self.installed_sorted != sorted {
            self.installed_sorted = sorted;
            self.reveal_selected |= self.selected.is_some();
        }
        self.shown_columns = self.usage.columns_for(&snapshot.columns);
        self.reconcile_problem_selection(cx);
        self.node_pools =
            list_model::fills_node_pools(&snapshot.columns, snapshot.rows.iter().map(|row| &**row));
        self.pending_sync
            .take_if(|pending| snapshot.version >= pending.version);
        self.shown = snapshot;
        self.rows = rows;
        // `drawn` indexes into the snapshot's columns, and the automation state and `SortBy` read
        // it before the next frame lays it out, so lay it out again for these columns now.
        self.drawn = self.layout(self.laid_out_width);
        self.resort_if_drawn_changed(cx);
        match &self.selected {
            None => self.selected_ix = None,
            Some(selected) if Some(&selected.uid) == uid.as_ref() => {
                self.selected_ix = position;
                // A row without a position here is filtered out: a later live update must not
                // scroll to it when it comes back.
                if std::mem::take(&mut self.reveal_selected)
                    && let Some(ix) = position
                {
                    self.scroll.scroll_to_item(ix, ScrollStrategy::Center);
                }
                let listed = self.follow_selected(&self.shown.clone(), cx);
                self.hidden_selected = uid.filter(|_| listed && position.is_none());
            }
            // The selection changed while this ran: find it again.
            Some(_) => self.dirty = true,
        }
        self.reconcile_problem_selection(cx);
        cx.notify();
    }

    /// Follows the selected object in `snapshot`: says so if it changed or is gone. Whether
    /// `snapshot` has it.
    fn follow_selected(&mut self, snapshot: &KindSnapshot, cx: &mut Context<Self>) -> bool {
        let Some(selected) = &mut self.selected else {
            return false;
        };
        let namespace = selected.namespace.as_deref();
        let found = find_row(snapshot, namespace, &selected.name)
            .map(|i| &snapshot.rows[i])
            .filter(|row| row.uid == selected.uid);
        match found {
            Some(row) => {
                self.selected_gone = false;
                self.selected_seen = rows_revision(snapshot, namespace);
                if row.resource_version != selected.resource_version {
                    selected.resource_version = row.resource_version.clone();
                    if self.cover.covered {
                        self.cover.selected_changed = true;
                    } else {
                        cx.emit(ListEvent::SelectedChanged);
                    }
                }
            }
            // Only a synced list proves the object is gone; a reconnecting one may be empty or
            // stale, and a limited one must have listed its namespace anew.
            None if snapshot.state.is_current()
                && !self.selected_gone
                && list_model::listing_proves_gone(
                    snapshot.limited_to.as_deref(),
                    namespace,
                    self.selected_seen,
                ) =>
            {
                self.selected_gone = true;
                self.cover.selected_changed = false;
                cx.emit(ListEvent::SelectedGone);
            }
            None => {}
        }
        found.is_some()
    }

    /// Whether the Problems filter, as it is now, hides the selected object. Judged on the
    /// newest rows, then on those drawn, whichever job last computed them.
    fn problems_hide_selected(&self) -> bool {
        let Some(selected) = &self.selected else {
            return false;
        };
        [&self.latest, &self.shown]
            .into_iter()
            .find_map(|rows| {
                find_row(rows, selected.namespace.as_deref(), &selected.name)
                    .map(|i| &rows.rows[i])
                    .filter(|row| row.uid == selected.uid)
            })
            .is_some_and(|row| self.problems.hides(&self.kind, &self.cluster, row))
    }

    /// Ends a selection the filter hides, so its detail closes and it is no action's target.
    pub(super) fn reconcile_problem_selection(&mut self, cx: &mut Context<Self>) {
        if self.problems_hide_selected() {
            self.hidden_selected = None;
            self.clear_selection(cx);
        }
    }

    fn old_revision_hidden(&self, snapshot: &KindSnapshot, row: &Row) -> bool {
        !self.show_old_revisions
            && OldRevisionColumns::for_list(self.kind.as_str(), &snapshot.columns)
                .is_some_and(|columns| columns.is_old(row))
            && (self.query.text.trim().is_empty()
                || !flint_core::view::text_filter(snapshot, &self.query.text, unix_now())(row))
    }

    fn hides_revision_selection(&self, snapshot: &KindSnapshot, selected: &Selected) -> bool {
        if self.show_old_revisions
            || self.kind.as_str() != list_model::OLD_REVISION_KIND
            || self.revealed_revision.as_deref() == Some(&selected.uid)
        {
            return false;
        }
        find_row(snapshot, selected.namespace.as_deref(), &selected.name)
            .map(|i| &snapshot.rows[i])
            .filter(|row| row.uid == selected.uid)
            .is_some_and(|row| self.old_revision_hidden(snapshot, row))
    }

    /// Keeps an edited revision visible before publishing rows that would hide it.
    /// Returns true when the rows need recomputing with the reveal.
    fn reconcile_revision_selection(
        &mut self,
        snapshot: &KindSnapshot,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(selected) = self
            .selected
            .as_ref()
            .filter(|selected| self.hides_revision_selection(snapshot, selected))
        else {
            return false;
        };
        if self
            .revision_detail
            .as_ref()
            .and_then(WeakEntity::upgrade)
            .is_some_and(|detail| {
                let detail = detail.read(cx);
                detail.object().uid == selected.uid && detail.has_unapplied_edit(cx)
            })
        {
            self.revealed_revision = Some(selected.uid.clone());
            return true;
        }
        self.hidden_selected = None;
        self.clear_selection_as(ListEvent::OldRevisionHidden, cx);
        false
    }

    pub(in crate::ui) fn track_revision_detail(&mut self, detail: &Entity<DetailView>) {
        if self.kind.as_str() == list_model::OLD_REVISION_KIND {
            self.revision_detail = Some(detail.downgrade());
        }
    }

    pub(in crate::ui) fn has_old_revision_toggle(&self) -> bool {
        self.old_revisions.in_scope > 0 || self.show_old_revisions
    }

    fn revision_excluded(&self, row: &Row) -> bool {
        self.revealed_revision.as_deref() != Some(&row.uid)
            && self.old_revision_hidden(&self.shown, row)
    }

    fn select_index(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(&row_ix) = self.rows.get(ix) else {
            return;
        };
        let row = &self.shown.rows[row_ix as usize];
        // Drawn from an earlier filter, with the new rows still being computed.
        if self.problems.hides(&self.kind, &self.cluster, row) || self.revision_excluded(row) {
            return;
        }
        self.problems.clear_hidden_pick();
        let row = &self.shown.rows[row_ix as usize];
        let selected = Selected {
            uid: row.uid.clone(),
            name: row.name.to_string(),
            namespace: row.namespace.as_deref().map(str::to_owned),
            resource_version: row.resource_version.clone(),
        };
        let seen = rows_revision(&self.shown, selected.namespace.as_deref());
        let before = self.selection_now();
        window.focus(&self.focus, cx);
        // A user's choice wins over a startup selection still waiting for its object.
        self.pending_select = None;
        self.missing = None;
        self.selected_seen = seen;
        self.selected_ix = Some(ix);
        self.selected_gone = false;
        self.scroll.scroll_to_item(ix, ScrollStrategy::Top);
        if self.selected.as_ref() != Some(&selected) {
            self.selection_before = Some(before);
            self.selected = Some(selected.clone());
            if self.revealed_revision.as_deref() != Some(&selected.uid)
                && self.revealed_revision.take().is_some()
            {
                self.recompute(cx);
            }
            cx.emit(ListEvent::Selected(Some(selected)));
        }
        cx.notify();
    }

    /// The position of the row with `uid` in the drawn order. Linear, so only for clicks.
    fn position_of(&self, uid: &str) -> Option<usize> {
        self.rows
            .iter()
            .position(|&i| &*self.shown.rows[i as usize].uid == uid)
    }

    /// Whether the row of object `uid` is the selected one, among those listed.
    pub(in crate::ui) fn lists_selected(&self, uid: &str) -> bool {
        self.selected_ix
            .and_then(|ix| self.rows.get(ix))
            .map(|&ix| &self.shown.rows[ix as usize])
            .is_some_and(|row| {
                *row.uid == *uid
                    && !self.problems.hides(&self.kind, &self.cluster, row)
                    && !self.revision_excluded(row)
            })
    }

    /// Whether the selected object's details are drawn, as the workspace last said.
    pub(in crate::ui) fn details_shown(&self) -> bool {
        self.details_shown
    }

    pub(in crate::ui) fn set_details_shown(&mut self, shown: bool, cx: &mut Context<Self>) {
        self.details_shown = shown;
        cx.notify();
    }

    pub fn clear_selection(&mut self, cx: &mut Context<Self>) {
        self.clear_selection_as(ListEvent::Selected(None), cx);
    }

    fn clear_selection_as(&mut self, event: ListEvent, cx: &mut Context<Self>) {
        // An object still waited for would be selected later, out of the blue.
        self.pending_select = None;
        self.select_first_in = None;
        self.missing = None;
        if self.selected.is_some() {
            self.selection_before = Some(self.selection_now());
            self.selected = None;
            self.selected_ix = None;
            self.cover.selected_changed = false;
            self.reveal_selected = false;
            cx.emit(event);
            if self.revealed_revision.take().is_some() {
                self.recompute(cx);
            }
            cx.notify();
        }
    }

    pub(in crate::ui) fn has_selection(&self) -> bool {
        self.selected.is_some()
    }

    fn selection_now(&self) -> SelectionBefore {
        SelectionBefore {
            selected: self.selected.clone(),
            revealed_revision: self.revealed_revision.clone(),
            seen: self.selected_seen,
            gone: self.selected_gone,
        }
    }

    /// Puts back the selection the last change replaced, saying nothing: whether there was one.
    pub(in crate::ui) fn undo_selection(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(before) = self.selection_before.take() else {
            return false;
        };
        self.revealed_revision = before.revealed_revision;
        if let Some(selected) = &before.selected
            && self.hides_revision_selection(&self.shown, selected)
        {
            self.revealed_revision = Some(selected.uid.clone());
        }
        self.selected = before.selected;
        self.selected_ix = self
            .selected
            .as_ref()
            .and_then(|s| self.position_of(&s.uid));
        self.selected_seen = before.seen;
        self.selected_gone = before.gone;
        self.reveal_selected = true;
        self.recompute(cx);
        cx.notify();
        true
    }

    /// Selects `wanted` again, as asked for before a question about leaving the row shown.
    pub(in crate::ui) fn reselect(
        &mut self,
        wanted: &Selected,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.position_of(&wanted.uid) {
            Some(ix) => self.select_index(ix, window, cx),
            None => self.select_listed(wanted.namespace.clone(), wanted.name.clone(), None, cx),
        }
    }

    /// Selects the first row, unless a row is selected or waiting to be.
    fn select_first_if_none(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected.is_none() && self.pending_select.is_none() {
            self.select_index(0, window, cx);
        }
    }

    fn select_prev(&mut self, _: &SelectPrev, window: &mut Window, cx: &mut Context<Self>) {
        let ix = self.selected_ix.map_or(0, |i| i.saturating_sub(1));
        self.select_index(ix, window, cx);
    }

    fn select_next(&mut self, _: &SelectNext, window: &mut Window, cx: &mut Context<Self>) {
        let last = self.rows.len().saturating_sub(1);
        let ix = self.selected_ix.map_or(0, |i| (i + 1).min(last));
        self.select_index(ix, window, cx);
    }

    fn select_first(&mut self, _: &SelectFirst, window: &mut Window, cx: &mut Context<Self>) {
        self.select_index(0, window, cx);
    }

    fn select_last(&mut self, _: &SelectLast, window: &mut Window, cx: &mut Context<Self>) {
        self.select_index(self.rows.len().saturating_sub(1), window, cx);
    }

    fn close_detail(&mut self, _: &CloseDetail, _: &mut Window, cx: &mut Context<Self>) {
        self.clear_selection(cx);
    }

    /// Sets or cycles the sort for the drawn column and reports the new sort to remember.
    fn toggle_sort(&mut self, action: &SortBy, descending: Option<bool>, cx: &mut Context<Self>) {
        let Some(column) = self.sortable_column(action) else {
            tracing::warn!(
                column = action.key.as_deref().unwrap_or(&action.column),
                "no sortable column is drawn"
            );
            return;
        };
        let key = column.key();
        self.query.sort = match descending {
            Some(descending) => Some(SortSpec {
                column: key,
                descending,
            }),
            None => list_model::next_sort(
                self.query.sort.as_ref(),
                &key,
                list_model::is_numeric(column),
            ),
        };
        self.reveal_selected = self.selected.is_some();
        cx.emit(ListEvent::SortChanged(self.query.sort.clone()));
        self.recompute(cx);
        cx.notify();
    }

    /// The columns of `columns` (the newest snapshot's) that are drawn now, matched by key: the
    /// ones a sort may apply to. Before the first layout, the columns the Wide setting shows.
    fn drawn_in(&self, columns: &[flint_core::Column]) -> Vec<usize> {
        if self.drawn.is_empty() {
            return list_model::drawn_columns(columns, self.show_wide, self.node_pools);
        }
        let drawn: Vec<usize> = self.drawn.iter().map(|&(col, _)| col).collect();
        list_model::map_drawn(&self.shown_columns, &drawn, columns)
    }

    /// Whether this list hides the values of the column at `index`, so nothing may be derived
    /// from them.
    pub(super) fn is_masked(&self, columns: &[flint_core::Column], index: usize) -> bool {
        is_masked_column(is_secret_list(self.kind.as_str()), columns, index)
    }

    /// The drawn columns of `columns` a sort may apply to: a remembered sort on a masked column
    /// stays suspended, with no arrow, since its rows are not ordered by it.
    fn sortable_in(&self, columns: &[flint_core::Column]) -> Vec<usize> {
        let mut drawn = self.drawn_in(columns);
        drawn.retain(|&col| !self.is_masked(columns, col));
        drawn
    }

    /// The drawn column the sort applies to, if it is drawn and not masked.
    pub(super) fn drawn_sort_column(&self) -> Option<usize> {
        let drawn: Vec<usize> = self
            .drawn
            .iter()
            .map(|&(col, _)| col)
            .filter(|&col| !self.is_masked(&self.shown_columns, col))
            .collect();
        list_model::sort_column(&self.shown_columns, self.query.sort.as_ref(), &drawn)
    }

    /// Sorts again when the sort's column came into view or left it with the layout, so a
    /// remembered sort is suspended while its column is not drawn and applies when it is.
    fn resort_if_drawn_changed(&mut self, cx: &mut Context<Self>) {
        if self.query.sort.is_some()
            && !self.drawn.is_empty()
            && self.drawn_sort_column().is_some() != self.sort_drawn
        {
            self.recompute(cx);
        }
    }

    /// Keep the requested columns reachable by horizontal scrolling, with room for usage bars.
    /// Name fits its content up to [`NAME_CAP_CHARS`] and narrow numeric columns are right-sized;
    /// spare width goes to the metric columns. With a row selected its detail is open beside the
    /// list: the columns fit the pane ([`layout::Fit`]) and stretch to fill its width.
    fn layout(&self, available: Option<f32>) -> Vec<(usize, f32)> {
        self.layout_columns(&self.shown_columns, available)
    }

    // Waiting for the first poll (or resuming after a pause) hides the columns.
    // Ask whether they would fit, so that waiting neither prevents a read nor
    // restarts one each time a narrow list's values expire.
    fn usage_fits(&mut self, available: Option<f32>) -> bool {
        if self.selected.is_none() || self.shown.columns.is_empty() {
            return true;
        }
        let visible = |columns: &[flint_core::Column], drawn: &[(usize, f32)]| {
            drawn
                .iter()
                .any(|&(i, _)| list_usage::is_usage(columns[i].role))
        };
        if self.shown_columns.len() > self.shown.columns.len() {
            return visible(&self.shown_columns, &self.drawn);
        }
        let columns = self.usage.with_usage(&self.shown.columns);
        visible(&columns, &self.layout_columns(&columns, available))
    }

    fn layout_columns(
        &self,
        columns: &[flint_core::Column],
        available: Option<f32>,
    ) -> Vec<(usize, f32)> {
        let mut drawn: Vec<_> = list_model::drawn_columns(columns, self.show_wide, self.node_pools)
            .into_iter()
            .map(|i| {
                let column = &columns[i];
                let chars = if i >= self.shown_columns.len() {
                    self.usage.expected_chars(column)
                } else {
                    self.widths.chars(i, column)
                };
                let width = if column.role == ColumnRole::Name {
                    layout::name_width(column, chars, self.marker_chars)
                } else {
                    column_width(column, chars)
                };
                (i, width)
            })
            .collect();
        if let Some(room) = available {
            let sort = self.query.sort.as_ref();
            layout::Fit {
                columns,
                cluster: None,
                room,
                beside_detail: self.selected.is_some(),
                rules: list_model::ShedRules {
                    ready_repeats_status: list_model::ready_repeats_status(self.kind.as_str()),
                    one_namespace: self.rows_in_one_namespace,
                },
                usage: self.usage.widths(),
                marker_chars: self.marker_chars,
            }
            .apply(&mut drawn, |i| {
                sort.is_some_and(|s| columns[i].key() == s.column)
            });
            let spare_room = room - SCROLLBAR_TRACK;
            widen_usage(&mut drawn, columns, spare_room, self.usage.widths());
            if self.selected.is_some() {
                stretch_to_room(&mut drawn, spare_room);
            }
        }
        drawn
    }

    fn render_rows(
        &mut self,
        range: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let focused = self.focus.is_focused(window);
        let cx: &Context<Self> = cx;
        let theme = cx.theme();
        let now = unix_now();
        let stale = !self.displayed_sync().is_current();
        // Secret rows show only identity columns: a printer column
        // added by an extension could show a value.
        let secrets = is_secret_list(self.kind.as_str());
        let ready_col = list_model::ready_column(&self.shown_columns)
            .filter(|&col| !is_masked_column(secrets, &self.shown_columns, col));
        let health = list_model::has_health_columns(self.kind.as_str());
        let selected_uid = self.selected.as_ref().map(|s| &*s.uid);
        let ncols = self.shown_columns.len().max(1);
        let namespace_hidden = !self
            .drawn
            .iter()
            .any(|&(col, _)| self.shown_columns[col].role == ColumnRole::Namespace);
        let pins = layout::pins(&self.drawn, &self.shown_columns, None, self.laid_out_width);
        let problems = self.problems.row_filter(&self.kind, &self.cluster);
        let row_height = self.row_height();
        let mut elements = Vec::with_capacity(range.len());
        for ix in range {
            let Some(&row_ix) = self.rows.get(ix) else {
                break;
            };
            let row = &self.shown.rows[row_ix as usize];
            let ready = ready_col.and_then(|col| list_model::ready_facts(row, col));
            let ready_health = ready.map(ReplicaFacts::health);
            let muted = stale || self.old_revisions.dims(row) || ready_health == Some(Health::Grey);
            let is_selected = selected_uid == Some(&*row.uid);
            let unjudged = problems.as_ref().is_some_and(|p| p.awaits_check(row));
            let select = SelectRow {
                namespace: row.namespace.as_deref().map(str::to_owned),
                name: row.name.to_string(),
            };
            let el = h_flex()
                .id(SharedString::from(format!("row-{}", row.uid)))
                .h(at_base(row_height))
                .w_full()
                .relative()
                .when(is_selected, |el| {
                    let style = super::theme::selected_row_style(theme, focused);
                    el.bg(style.fill)
                        .hover(move |el| el.bg(style.hover_fill))
                        .child(pinned::keep(
                            super::theme::selection_edge_with_width(
                                style.edge_color,
                                px(0.),
                                style.edge_width,
                            ),
                            &self.hscroll,
                            false,
                        ))
                        .when_some(style.focus_ring, |el, ring| {
                            el.child(super::theme::selected_row_focus_ring(ring))
                        })
                })
                .when(!is_selected, |el| el.hover(|el| el.bg(theme.table_hover)))
                .when(muted, |el| el.text_color(theme.muted_foreground))
                // By name, not position: rows may have been reordered by the time the press
                // is handled. On the press, not the click: GPUI drops a click whose row is no
                // longer under the pointer on release, and a live list moves rows (#753).
                .on_mouse_down(MouseButton::Left, registry::on_click(select.clone()));
            let finished = health
                && list_model::row_finished(&self.shown_columns, |i| {
                    cell_text(row, i, now).to_string()
                });
            let flags = list_model::RowFlags {
                stale: muted,
                health,
                finished,
                masked: false,
            };
            let mut cells = Vec::with_capacity(self.drawn.len());
            for &(col, width) in &self.drawn {
                let column = &self.shown_columns[col];
                let ready = ready.filter(|_| ready_col == Some(col));
                let dot = ready.and(ready_health);
                let usage_column = list_usage::is_usage(column.role);
                let usage_widths = self.usage.widths();
                let slot_chars = usage_widths.slot_chars(column.role);
                let bar_width = usage_bar_width(column.role, width, slot_chars);
                let bar_room = bar_room(column.role, bar_width, usage_widths);
                let bar = usage_column
                    .then(|| self.usage.bar(column.role, row_ix as usize))
                    .flatten();
                let namespace = self.namespace_cell(column.role, row);
                let list_model::CellStyle {
                    shown,
                    tooltip,
                    tone,
                    numeric,
                    mono,
                } = list_model::CellStyle::of(
                    column,
                    || match &namespace {
                        Some(cell) => SharedString::from(cell.text.as_str()),
                        None => self.shown_cell(row_ix as usize, col, now),
                    },
                    list_model::text_width(
                        column,
                        row,
                        secrets,
                        width
                            - bar_room
                            - ready_room(dot)
                            - problems::unjudged_room(unjudged, column.role),
                    ),
                    list_model::RowFlags {
                        masked: is_masked_column(secrets, &self.shown_columns, col),
                        ..flags
                    },
                );
                let tooltip = ready_tooltip(ready, &shown, tooltip);
                // With its column hidden, the Name cell is where the namespace can be read.
                let tooltip = match row.namespace.as_deref() {
                    Some(namespace) if namespace_hidden && column.role == ColumnRole::Name => {
                        Some(SharedString::from(format!("{namespace}/{}", row.name)))
                    }
                    _ => tooltip,
                };
                let tooltip = match usage_column
                    .then(|| self.usage.hover(column.role, row_ix as usize, &self.shown))
                    .flatten()
                {
                    Some(hover) => Some(SharedString::from(hover)),
                    None => tooltip,
                };
                let tooltip = if column.role == ColumnRole::NamespaceProblems {
                    Some(SharedString::from(column.description.as_ref()))
                } else {
                    namespace
                        .and_then(|cell| cell.hover)
                        .map(SharedString::from)
                        .or(tooltip)
                };
                let cell = div()
                    .id(("cell", ix * ncols + col))
                    .h_full()
                    .flex()
                    .items_center()
                    .px_2()
                    .min_w_0()
                    .w(at_base(width))
                    .flex_none()
                    .when(mono, |el| el.font_family(theme.mono_font_family.clone()))
                    .map(|el| match tone {
                        // A healthy status reads green, so the Status column is colored text
                        // throughout (green, amber, red) with no badges or dots.
                        list_model::Tone::Normal
                            if health
                                && !muted
                                && list_model::healthy_status(&column.name, &shown) =>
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
                    .gap(px(USAGE_BAR_GAP))
                    .when_some(dot, |el, health| {
                        el.gap(px(READY_DOT_GAP)).child(ready_dot(health, theme))
                    })
                    .when_some(bar, |el, bar| {
                        el.child(usage_bar(
                            bar,
                            bar_width,
                            theme,
                            format!("usage-bar-{}-{:?}", row.uid, column.role),
                        ))
                    })
                    .child(value_slot(
                        shown,
                        usage_column.then_some(slot_chars),
                        bar,
                        theme,
                    ))
                    .when(column.role == ColumnRole::Name, |el| {
                        el.children(managed::marker(&row.uid, row, secrets, theme))
                            .children(
                                (!secrets)
                                    .then(|| super::held::marker(&row.uid, row, theme))
                                    .flatten(),
                            )
                            .when(unjudged, |el| {
                                el.child(problems::unjudged_marker(&row.uid, theme))
                            })
                    })
                    .when_some(tooltip, |el, text| el.tooltip(list_tooltip(text)));
                cells.push(cell.into_any_element());
            }
            let reason = self.why.as_ref().map(|why| {
                problems::reason_line(
                    &row.uid,
                    why.reason(row),
                    self.laid_out_width,
                    &self.hscroll,
                    theme,
                )
            });
            let cells = pinned::cells(cells, pins, &self.hscroll);
            let el = problems::row_lines(el, cells, reason).test_support();
            elements.push(match self.row_menus.has_builder() {
                // A right-click selects the row (a mouse down, before the menu opens on it), so
                // the menu acts on it.
                true => {
                    let press = row_menu::row_press(
                        registry::on_click::<(), _>(select),
                        row.uid.to_string(),
                        cx.weak_entity(),
                    );
                    let on_right = press.clone();
                    div()
                        .id(SharedString::from(format!("row-menu-{}", row.uid)))
                        .relative()
                        .w_full()
                        // not-an-action: opens the menu; `row_press` selects through the registry.
                        .on_mouse_down(MouseButton::Right, move |event, window, cx| {
                            on_right(event.position, window, cx);
                            cx.stop_propagation();
                        })
                        .child(el)
                        .child(long_press_area(press))
                        .into_any_element()
                }
                false => el.into_any_element(),
            });
        }
        elements
    }

    fn render_header(&self, theme: &Theme, _cx: &Context<Self>) -> impl IntoElement {
        let header = h_flex()
            .h(at_base(COLUMN_HEADER_HEIGHT))
            .w_full()
            .flex_none()
            .bg(theme.table_head)
            .text_color(theme.table_head_foreground)
            .text_xs();
        let sorted_col = self.drawn_sort_column();
        let mut cells = Vec::with_capacity(self.drawn.len());
        for &(col, width) in &self.drawn {
            let column = &self.shown_columns[col];
            let name = column.name.to_string();
            let sorted = (sorted_col == Some(col))
                .then(|| self.query.sort.as_ref().map(|s| s.descending))
                .flatten();
            let numeric = list_model::is_numeric(column);
            let sortable = !self.is_masked(&self.shown_columns, col);
            let tip = header_tooltip(column, &self.usage, &self.kind, sorted);
            // By key: a header shared by two columns sorts the one clicked.
            let click = SortBy {
                column: name.clone(),
                key: Some(column.key()),
            };
            cells.push(
                HeaderCell {
                    id: header_id(&self.shown_columns, col),
                    name,
                    tip,
                    width,
                    sorted,
                    sortable,
                    numeric,
                    centered: list_usage::is_usage(column.role),
                }
                .render(theme, None, click)
                .into_any_element(),
            );
        }
        let pins = layout::pins(&self.drawn, &self.shown_columns, None, self.laid_out_width);
        header
            .children(pinned::cells(cells, pins, &self.hscroll))
            .child(div().flex_1())
    }

    fn render_toolbar(&self, theme: &Theme, _cx: &Context<Self>) -> impl IntoElement {
        let snapshot = &self.shown;
        let count = self.row_count();
        let wide = list_model::has_wide_columns(&snapshot.columns);
        let compact = compact_toolbar(self.laid_out_width);
        toolbar(theme, self.label.clone(), compact)
            .child(
                div()
                    .id("row-count")
                    .test_support()
                    .text_xs()
                    .flex_none()
                    .font_features(tabular_figures())
                    .text_color(theme.muted_foreground)
                    .child(count.text)
                    .tooltip(move |window, cx| Tooltip::new(count.tip.clone()).build(window, cx)),
            )
            .child(state_chip(self.displayed_sync(), self.shown.feed, theme))
            .when(self.has_old_revision_toggle(), |el| {
                el.child(
                    h_flex()
                        .gap_1()
                        .min_w_0()
                        .when_some(self.old_revisions_text(), |el, text| {
                            el.child(
                                div()
                                    .id("old-revisions-hidden")
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(text.clone())
                                    .tooltip(move |window, cx| {
                                        Tooltip::new(text.clone()).build(window, cx)
                                    }),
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
                                .on_click(registry::on_click(ToggleOldRevisions)),
                        ),
                )
            })
            .when(self.usage.no_feed(), |el| {
                el.child(
                    div()
                        .id("list-usage-no-feed")
                        .text_xs()
                        .flex_none()
                        .text_color(theme.muted_foreground)
                        .child("No usage")
                        .aria_label(list_usage::NO_FEED_HINT)
                        .test_support()
                        .tooltip(|window, cx| {
                            Tooltip::new(list_usage::NO_FEED_HINT).build(window, cx)
                        }),
                )
            })
            .child(div().flex_1())
            .when(problems::ProblemListKind::of(&self.kind).is_some(), |el| {
                el.child(
                    problems::toggle_button(self.problems.is_on(), self.laid_out_width)
                        .on_click(registry::on_click(ToggleProblemsOnly)),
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
                        .on_click(registry::on_click(ToggleWide)),
                )
            })
            .child(filter_box(
                &self.filter,
                FILTER_TOOLTIP,
                self.namespaced.then_some(self.query.namespaces.as_slice()),
                self.zoom,
            ))
    }

    /// How many old revisions are hidden, once the rows drawn say.
    fn old_revisions_text(&self) -> Option<String> {
        (self.old_revisions.hidden_text()).filter(|_| !self.is_stale())
    }

    /// The toolbar's count: rows passing the text filter out of those in the selected
    /// namespaces, with the cluster's total in its tooltip.
    pub fn row_count(&self) -> list_model::RowCount {
        if self.is_stale() {
            return list_model::RowCount {
                text: "…".to_owned(),
                tip: format!("Loading {}", self.label),
            };
        }
        let namespaces: &[String] = if self.shown.namespaced {
            self.scope()
        } else {
            &[]
        };
        list_model::row_count(
            self.rows.len(),
            self.scoped - self.old_revisions.hidden_in_scope,
            self.shown.rows.len() - self.old_revisions.hidden_total,
            namespaces,
            !self.rows_text.trim().is_empty() || self.problems.is_on(),
        )
    }

    /// The message shown instead of rows, if any.
    fn placeholder(&self, theme: &Theme) -> Option<AnyElement> {
        let snapshot = &self.shown;
        let label = &self.label;
        let loading = || {
            h_flex()
                .id("list-placeholder")
                .size_full()
                .justify_center()
                .items_center()
                .gap_2()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(Spinner::new().small())
                .child(format!("Loading {label}…"))
                .test_support()
                .into_any_element()
        };
        if self.is_stale() {
            return Some(loading());
        }
        let message = |title: String, detail: Option<String>, color: Hsla| {
            v_flex()
                .id("list-placeholder")
                .size_full()
                .items_center()
                .justify_center()
                .gap_1()
                .p_6()
                .child(
                    div()
                        .id("list-placeholder-title")
                        .text_sm()
                        .text_color(color)
                        .aria_label(title.clone())
                        .child(title)
                        .test_support(),
                )
                .when_some(detail, |el, detail| {
                    el.child(
                        div()
                            .id("list-placeholder-detail")
                            .max_w(px(560.))
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .aria_label(detail.clone())
                            .child(detail)
                            .test_support(),
                    )
                })
                .test_support()
                .into_any_element()
        };
        if snapshot.rows.is_empty()
            && let Some(title) = access_title(
                self.displayed_sync(),
                label,
                self.sync_snapshot().limited_to.as_deref(),
            )
        {
            let detail = match self.displayed_sync() {
                // Nothing to fall back to: the error says how to pick namespaces.
                SyncState::Failed { error, .. } if self.sync_snapshot().limited_to.is_some() => {
                    Some(error.clone())
                }
                SyncState::Failed { error, .. } => {
                    Some(format!("{error}\nFlint retries in the background."))
                }
                _ => None,
            };
            return Some(message(title, detail, theme.muted_foreground));
        }
        match self.displayed_sync() {
            SyncState::Idle | SyncState::Loading if snapshot.rows.is_empty() => Some(loading()),
            SyncState::Unavailable => Some(message(
                format!("This cluster does not serve {label}."),
                Some(format!("{} is not in its API discovery.", self.kind)),
                theme.muted_foreground,
            )),
            SyncState::Failed { error, .. } if snapshot.rows.is_empty() => Some(message(
                format!("Could not list {label}"),
                Some(match &self.sync_snapshot().limited_to {
                    // Nothing to fall back to: the error says how to pick namespaces.
                    Some(_) => error.clone(),
                    None => format!("{error}\nFlint retries in the background."),
                }),
                theme.danger,
            )),
            SyncState::Reconnecting { error } if snapshot.rows.is_empty() => Some(message(
                format!("Reconnecting to list {label}…"),
                error.clone(),
                theme.warning,
            )),
            SyncState::RetryingRefusal { error, .. } if snapshot.rows.is_empty() => Some(message(
                format!("Reconnecting to list {label}…"),
                Some(error.clone()),
                theme.warning,
            )),
            // No rows yet for the namespaces selected now: nothing can be said about them.
            _ if self.restoring_filter
                || (self.rows.is_empty() && self.rows_namespaces != self.scope()) =>
            {
                Some(
                    h_flex()
                        .id("list-placeholder")
                        .size_full()
                        .justify_center()
                        .items_center()
                        .gap_2()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(Spinner::new().small())
                        .child(
                            div()
                                .id("list-filtering")
                                .child(format!("Filtering {label}…"))
                                .test_support(),
                        )
                        .test_support()
                        .into_any_element(),
                )
            }
            _ if self.rows.is_empty() && self.query.only.is_some() => {
                let only = self.query.only.as_ref().map_or("", |only| &only.label);
                Some(message(
                    format!("No {only}"),
                    Some(format!("Open {label} in the navigation to see all.")),
                    theme.muted_foreground,
                ))
            }
            _ if self.rows.is_empty() => {
                let hidden =
                    snapshot.rows.len() - self.old_revisions.hidden_total - self.filter_matches;
                Some(if snapshot.rows.is_empty() {
                    message(format!("No {label}"), None, theme.muted_foreground)
                } else if self.namespaced && !self.query.namespaces.is_empty() && self.scoped == 0 {
                    // The namespace filter names nothing the cluster has rows in (a typed
                    // name that does not exist): say which, and offer the way out.
                    let title = format!(
                        "No {label} in {}",
                        list_model::missing_namespaces_text(&self.query.namespaces)
                    );
                    // The words give way in a short or narrow pane; the button keeps its space.
                    v_flex()
                        .id("list-placeholder")
                        .size_full()
                        .overflow_hidden()
                        .items_center()
                        .justify_center()
                        .gap_2()
                        .p_2()
                        .child(
                            div()
                                .id("missing-namespace-text")
                                .max_w_full()
                                .min_h_0()
                                .flex_shrink(1.)
                                .truncate()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .aria_label(title.clone())
                                .child(title)
                                .test_support(),
                        )
                        .child(
                            div()
                                .max_w_full()
                                .min_h_0()
                                .flex_shrink(1.)
                                .truncate()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(format!("{} in other namespaces.", snapshot.rows.len())),
                        )
                        .child(
                            div().flex_none().child(
                                Button::new("show-all-namespaces")
                                    .small()
                                    .label("Show All Namespaces")
                                    .on_click(registry::on_click(ShowAllNamespaces)),
                            ),
                        )
                        .test_support()
                        .into_any_element()
                } else if hidden > 0 {
                    message(
                        format!("No {label} match the filters"),
                        Some(format!("{hidden} hidden by the namespace or text filter.")),
                        theme.muted_foreground,
                    )
                } else if self.problems.is_checked(&self.kind, &self.cluster) {
                    message(
                        format!("No problems found in {label}"),
                        Some("Turn off Problems to see every row.".to_owned()),
                        theme.muted_foreground,
                    )
                } else {
                    message(format!("No {label}"), None, theme.muted_foreground)
                })
            }
            _ => None,
        }
    }

    /// What the list says when a filter hides the selected object's row, and whether its details
    /// still show: its namespace is outside the namespace filter (opened from the resource switcher),
    /// or the rows computed for the current text exclude it.
    pub(in crate::ui) fn filtered_out_text(&self) -> Option<String> {
        let selected = self.selected.as_ref()?;
        let filter = self.scope();
        let details = if self.details_shown {
            "; its details are shown"
        } else {
            ""
        };
        if let Some(namespace) = selected.namespace.as_deref()
            && self.namespaced
            && !filter.is_empty()
            && !filter.iter().any(|n| n == namespace)
        {
            return Some(format!(
                "{} is in namespace {namespace}, outside the namespace filter, so its row is \
                 hidden{details}.",
                selected.name
            ));
        }
        let hidden_by_text = !self.restoring_filter
            && !self.query.text.trim().is_empty()
            && self.rows_text == self.query.text
            && self.hidden_selected.as_deref() == Some(&*selected.uid);
        hidden_by_text.then(|| {
            format!(
                "{} does not match the text filter, so its row is hidden{details}.",
                selected.name
            )
        })
    }

    /// Banners over the rows: an object asked for that is gone, or whose row the namespace
    /// filter hides; not current (reconnecting, failing), limited to some namespaces by
    /// permissions, or without server columns.
    fn banners(&self, theme: &Theme) -> Vec<AnyElement> {
        let snapshot = &self.shown;
        let mut banners = Vec::new();
        if let Some(text) = self.missing_text() {
            banners.push(
                notice("list-missing", text, theme.warning)
                    .test_support()
                    .into_any_element(),
            );
        }
        if let Some(text) = self.filtered_out_text() {
            banners.push(
                notice("list-filtered-out", text, theme.info)
                    .test_support()
                    .into_any_element(),
            );
        }
        if let Some(hint) = self.usage.hint().filter(|_| !self.usage.no_feed()) {
            // The install command is on the Overview, where it can be copied.
            let install = hint == list_usage::NOT_INSTALLED_HINT;
            let hint = SharedString::from(hint.into_owned());
            let line = notice("list-usage-hint", hint.clone(), theme.muted_foreground)
                .aria_label(hint)
                .test_support();
            banners.push(if install {
                h_flex()
                    .gap_2()
                    .child(line)
                    .child(
                        Button::new("list-open-overview")
                            .xsmall()
                            .ghost()
                            .label("Open Overview")
                            .on_click(registry::on_click(ShowMetricsInstall)),
                    )
                    .into_any_element()
            } else {
                line.into_any_element()
            });
        }
        if let Some(only) = &self.query.only {
            let across = if self.query.namespaces.is_empty() {
                ""
            } else {
                ", in any namespace"
            };
            let text = match &only.found_by {
                FoundBy::Overview | FoundBy::Held => format!(
                    "Showing the {} the overview found{across}. Open {} in the navigation to see all.",
                    only.label, self.label
                ),
                FoundBy::ExternalSecrets => format!(
                    "Showing the {}, as the External Secrets screen counted them{across}. Open {} in \
                     the navigation to see all.",
                    only.label, self.label
                ),
                FoundBy::Workload(name) => format!(
                    "Showing the {} of {name}{across}. Open {} in the navigation to see all.",
                    only.label, self.label
                ),
            };
            banners.push(
                notice("list-problem-filter", text.clone(), theme.info)
                    .aria_label(text)
                    .test_support()
                    .into_any_element(),
            );
        }
        if let Some(text) = self.problems_note() {
            banners.push(
                notice(problems::UNCHECKED_BANNER, text.clone(), theme.warning)
                    .aria_label(text)
                    .test_support()
                    .into_any_element(),
            );
        }
        if let Some(text) = self
            .sync_snapshot()
            .limited_to
            .as_ref()
            .and_then(|limit| limited_banner(&self.label, limit))
        {
            banners.push(
                notice("list-limited", text, theme.info)
                    .test_support()
                    .into_any_element(),
            );
        }
        let has_rows = !snapshot.rows.is_empty();
        let state = match self.displayed_sync() {
            // With no rows the placeholder says it all: there is nothing to call out of date.
            s @ SyncState::RetryingRefusal { .. } if s.is_checking_access() && !has_rows => None,
            s @ SyncState::RetryingRefusal { error, .. } if s.is_checking_access() => Some((
                theme.muted_foreground,
                self.access_banner("Checking access", error),
            )),
            s @ SyncState::Failed { error, .. } if s.is_no_access() && has_rows => Some((
                theme.muted_foreground,
                self.access_banner("No access", error),
            )),
            SyncState::Reconnecting { error: Some(e) }
            | SyncState::RetryingRefusal { error: e, .. } => Some((
                theme.warning,
                format!("Reconnecting. These rows may be out of date: {e}"),
            )),
            SyncState::Reconnecting { error: None } => Some((
                theme.warning,
                "Reconnecting. These rows may be out of date.".to_owned(),
            )),
            SyncState::Failed { error, .. } if !snapshot.rows.is_empty() => Some((
                theme.danger,
                format!("The list failed and is retried. These rows may be out of date: {error}"),
            )),
            _ if snapshot.format == ListFormat::Fallback => Some((
                theme.muted_foreground,
                "This API returned no table: showing name, namespace and age only.".to_owned(),
            )),
            _ => None,
        };
        if let Some((color, text)) = state {
            banners.push(
                notice("list-banner", text, color)
                    .test_support()
                    .into_any_element(),
            );
        }
        banners
    }

    /// The banner for a denial over cached rows. Only rows the filters leave on show can be
    /// called out of date.
    fn access_banner(&self, status: &str, error: &str) -> String {
        if self.rows.is_empty() {
            format!("{status}: {error}")
        } else {
            format!("{status}. These rows may be out of date: {error}")
        }
    }
}

/// What the list is titled while an account's access is the question. `None` for anything that
/// is not a denial: a missing API must not read as a permissions problem. A settled denial of
/// a namespace-limited list names the namespaces tried.
fn access_title(
    state: &SyncState,
    label: &str,
    limit: Option<&flint_core::NamespaceLimit>,
) -> Option<String> {
    if state.is_checking_access() {
        Some(format!("Checking access to {label}…"))
    } else if state.is_no_access() {
        Some(
            match limit.map(|l| (l.listed.as_slice(), l.denied.as_slice())) {
                Some(([], [namespace])) => format!("No access to {label} in {namespace}"),
                Some(([], denied)) if !denied.is_empty() => {
                    format!("No access to {label} in {} namespaces", denied.len())
                }
                _ => format!("No access to {label}"),
            },
        )
    } else {
        None
    }
}

/// The revision of the rows of `snapshot` an object in `namespace` is in: that namespace's own
/// list on a namespace-limited list, else the whole list's. `None` when no watch built it.
fn rows_revision(snapshot: &KindSnapshot, namespace: Option<&str>) -> Option<u64> {
    let revision = match (&snapshot.limited_to, namespace) {
        (Some(limit), Some(namespace)) => limit.revision_of(namespace)?,
        _ => snapshot.revision,
    };
    (revision > 0).then_some(revision)
}

/// Where the namespaces a list left out past its cap are picked: a cluster's own namespace
/// filter, which a cluster set's list does not offer, so a set member's text says to select
/// that cluster first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NamespacePick {
    /// The list's own namespace filter.
    Filter,
    /// The namespace filter of the member's cluster, once selected.
    SelectCluster,
}

/// "Showing Pods in 2 namespaces only (demo, team-a): you may not list Pods in all namespaces."
/// Then the namespaces whose lists failed, and how many were left out, if any. A list that
/// listed no namespace leaves the first sentence out: its state says why.
pub fn limited_text(
    label: &str,
    limit: &flint_core::NamespaceLimit,
    pick: NamespacePick,
) -> String {
    let mut sentences = Vec::new();
    if !limit.listed.is_empty() {
        let names = limit.listed.join(", ");
        let count = match limit.listed.len() {
            1 => "1 namespace".to_owned(),
            n => format!("{n} namespaces"),
        };
        sentences.push(format!(
            "Showing {label} in {count} only ({names}): you may not list {label} in all namespaces."
        ));
    }
    // A lane fails on a 403 or a 404, and the limit does not say which: claim neither.
    if !limit.denied.is_empty() {
        sentences.push(format!(
            "Could not list {label} in: {}.",
            limit.denied.join(", ")
        ));
    }
    sentences.extend(unlisted_text(limit, pick));
    sentences.join(" ")
}

/// The banner of a namespace-limited list: [`limited_text`], when it lists some namespaces or
/// left some out. One that listed none and left none out has its state say why.
pub fn limited_banner(label: &str, limit: &flint_core::NamespaceLimit) -> Option<String> {
    (!limit.listed.is_empty() || limit.unlisted > 0)
        .then(|| limited_text(label, limit, NamespacePick::Filter))
}

/// "3 more namespaces were not listed: ...", for a list that left namespaces out past its cap.
pub fn unlisted_text(limit: &flint_core::NamespaceLimit, pick: NamespacePick) -> Option<String> {
    let (it, them) = match pick {
        NamespacePick::Filter => (
            "pick it in the namespace filter",
            "pick the ones you need in the namespace filter",
        ),
        NamespacePick::SelectCluster => (
            "select this cluster to pick it in its namespace filter",
            "select this cluster to pick the ones you need in its namespace filter",
        ),
    };
    match limit.unlisted {
        0 => None,
        1 => Some(format!("1 more namespace was not listed: {it}.")),
        n => Some(format!("{n} more namespaces were not listed: {them}.")),
    }
}

impl list_model::CellText for SharedString {
    fn from_static(text: &'static str) -> Self {
        SharedString::new_static(text)
    }
}

/// A cell's text, without copying text the row already shares.
fn cell_text(row: &Row, col: usize, now: i64) -> SharedString {
    match row.cells.get(col) {
        Some(Cell::Text(text)) => SharedString::from(text.clone()),
        _ => SharedString::from(row.cell_text(col, now).into_owned()),
    }
}

const READY_DOT_SIZE: f32 = 6.;
const READY_DOT_GAP: f32 = 4.;

fn ready_room(health: Option<Health>) -> f32 {
    if health.is_some() {
        READY_DOT_SIZE + READY_DOT_GAP
    } else {
        0.
    }
}

fn ready_dot(health: Health, theme: &Theme) -> impl IntoElement {
    let color = match health {
        Health::Red => theme.danger,
        Health::Amber => theme.warning,
        Health::Green => theme.success,
        Health::Grey => theme.muted_foreground,
    };
    let dot = div()
        .flex_none()
        .size(px(READY_DOT_SIZE))
        .rounded_full()
        .bg(color);
    #[cfg(test)]
    let dot = dot.id("ready-dot").test_support();
    dot
}

fn ready_tooltip(
    facts: Option<&ReplicaFacts>,
    shown: &SharedString,
    tooltip: Option<SharedString>,
) -> Option<SharedString> {
    if let Some(details) = facts.map(ReplicaFacts::details)
        && !details.is_empty()
    {
        return Some(format!("{shown}\n{details}").into());
    }
    tooltip
}

/// Explains how the Status column sorts (by health, not alphabetically).
const STATUS_SORT_ORDER: &str = "Ascending: problems, waiting, healthy, then other statuses A to Z, blank last. Descending: the reverse. Ties: namespace, then name.";

/// Title and sort-order explanation for a Status column header tooltip.
fn status_header_tooltip(name: &str, sorted: Option<bool>) -> (String, &'static str) {
    let title = match sorted {
        Some(false) => format!("{name}: problems first"),
        Some(true) => format!("{name}: problems last"),
        None => name.to_owned(),
    };
    (title, STATUS_SORT_ORDER)
}

fn header_tooltip(
    column: &flint_core::Column,
    usage: &ListUsage,
    kind: &KindId,
    sorted: Option<bool>,
) -> String {
    let status = is_status_column(column).then(|| status_header_tooltip(&column.name, sorted));
    let mut tip = match &status {
        Some((title, _)) => title.clone(),
        None => column.name.to_string(),
    };
    if !column.description.is_empty() {
        tip.push('\n');
        tip.push_str(&column.description);
    }
    if let Some((_, order)) = status {
        tip.push('\n');
        tip.push_str(order);
    }
    if let Some(legend) = usage.legend(column.role, kind) {
        tip.push('\n');
        tip.push_str(&legend);
    }
    tip
}

struct HeaderCell {
    id: String,
    name: String,
    tip: String,
    width: f32,
    sorted: Option<bool>,
    sortable: bool,
    numeric: bool,
    centered: bool,
}

impl HeaderCell {
    fn render<A: Action>(
        self,
        theme: &Theme,
        focus: Option<FocusHandle>,
        click: A,
    ) -> impl IntoElement {
        let Self {
            id,
            name,
            tip,
            width,
            sorted,
            sortable,
            numeric,
            centered,
        } = self;
        h_flex()
            .id(SharedString::from(id))
            .aria_label(name.clone())
            .h_full()
            .px_2()
            .gap_1()
            .min_w_0()
            .when(sortable, |el| {
                let el = el.cursor_pointer().hover(|el| el.bg(theme.table_hover));
                match focus {
                    Some(focus) => el.on_click(registry::on_click_in(focus, click)),
                    None => el.on_click(registry::on_click(click)),
                }
            })
            .w(at_base(width))
            .flex_none()
            .map(|el| {
                if centered {
                    el.justify_center()
                } else if numeric {
                    el.justify_end()
                } else {
                    el
                }
            })
            .child(div().truncate().child(name))
            .when_some(sorted, |el, descending| {
                el.child(
                    Icon::new(if descending {
                        IconName::SortDescending
                    } else {
                        IconName::SortAscending
                    })
                    .xsmall()
                    .text_color(theme.foreground),
                )
            })
            .tooltip(list_tooltip(tip.into()))
            .test_support()
    }
}

fn list_tooltip(text: SharedString) -> impl Fn(&mut Window, &mut App) -> AnyView {
    move |window, cx| {
        #[cfg(test)]
        LIST_TOOLTIPS.with_borrow_mut(|tips| tips.push(text.to_string()));
        Tooltip::new(text.clone()).build(window, cx)
    }
}

/// The element id of column `col`'s header: `sort-<header>`, with the column's index appended
/// when another column has the same header.
fn header_id(columns: &[flint_core::Column], col: usize) -> String {
    let name = &columns[col].name;
    if columns.iter().filter(|c| c.name == *name).count() > 1 {
        format!("sort-{name}-{col}")
    } else {
        format!("sort-{name}")
    }
}

/// The row of `name` in `namespace`, found by binary search (rows are sorted by namespace,
/// then name).
pub fn find_row(snapshot: &KindSnapshot, namespace: Option<&str>, name: &str) -> Option<usize> {
    let range = snapshot.namespace_range(namespace.unwrap_or(""));
    let start = range.start;
    snapshot.rows[range]
        .binary_search_by(|r| (*r.name).cmp(name))
        .ok()
        .map(|i| start + i)
}

/// Extra space before the right-aligned memory group, outside the bar and value.
const USAGE_GROUP_GAP: f32 = 12.;
/// The usual and maximum width of a usage bar, and the gap between it and its value. A tight list
/// narrows it to [`layout::USAGE_BAR_MIN_WIDTH`].
const USAGE_BAR_WIDTH: f32 = 48.;
const USAGE_BAR_MAX_WIDTH: f32 = 148.;
const USAGE_BAR_GAP: f32 = 8.;

/// Numeric columns (Restarts, Age, counts; not Ready, whose text can be long): proportional tabular figures
/// and compact uppercase headers need less width per character than monospace names.
fn is_narrow_numeric(column: &flint_core::Column) -> bool {
    !list_usage::is_usage(column.role)
        && column.role != ColumnRole::Ready
        && !(column.role == ColumnRole::Value && column.name.eq_ignore_ascii_case("Ready"))
        && list_model::is_numeric(column)
}

/// The base drawn pixel width of `column` at `chars` measured characters.
fn column_width(column: &flint_core::Column, chars: usize) -> f32 {
    let (chars, char_width) = if column.role == ColumnRole::Name {
        (chars.min(NAME_CAP_CHARS), CHAR_WIDTH)
    } else if is_narrow_numeric(column) {
        (chars, NUMERIC_CHAR_WIDTH)
    } else {
        (chars, CHAR_WIDTH)
    };
    let gap = if column.role == ColumnRole::MemoryUsage {
        USAGE_GROUP_GAP
    } else {
        0.
    };
    chars as f32 * char_width + CELL_PADDING + gap
}

/// Gives spare list width to the drawn usage columns (CPU, Memory), split evenly up to the bar
/// width cap so metric bars expand into the room freed by right-sized columns. A column without
/// bars takes none: its values would only move away from the column before it.
fn widen_usage(
    drawn: &mut [(usize, f32)],
    columns: &[flint_core::Column],
    room: f32,
    usage: list_usage::UsageWidths,
) {
    let has_bars = |i: usize| {
        let role = columns[i].role;
        list_usage::is_usage(role) && usage.has_bars(role)
    };
    let total: f32 = drawn.iter().map(|(_, w)| *w).sum();
    let spare = room - total;
    if spare <= 0. {
        return;
    }
    let count = drawn.iter().filter(|&&(i, _)| has_bars(i)).count();
    if count == 0 {
        return;
    }
    let max_extra = USAGE_BAR_MAX_WIDTH - USAGE_BAR_WIDTH;
    let extra = (spare / count as f32).min(max_extra);
    for (i, width) in drawn.iter_mut() {
        if has_bars(*i) {
            *width += extra;
        }
    }
}

/// Stretches the drawn columns proportionally to fill `room` when the detail pane is open, so no
/// unused strip sits to the right of the last column.
fn stretch_to_room(drawn: &mut [(usize, f32)], room: f32) {
    let total: f32 = drawn.iter().map(|(_, w)| *w).sum();
    if total <= 0. || total >= room || drawn.is_empty() {
        return;
    }
    let scale = room / total;
    let mut used = 0.;
    let last = drawn.len() - 1;
    for (_, width) in &mut drawn[..last] {
        *width = (*width * scale).floor();
        used += *width;
    }
    drawn[last].1 = (room - used).max(0.);
}

/// The width of a usage bar in a column `width` wide, expanding into extra column width up to
/// [`USAGE_BAR_MAX_WIDTH`] while keeping the group gap and value slot intact.
fn usage_bar_width(role: ColumnRole, width: f32, slot_chars: usize) -> f32 {
    let group_gap = if role == ColumnRole::MemoryUsage {
        USAGE_GROUP_GAP
    } else {
        0.
    };
    let slot = slot_chars as f32 * CHAR_WIDTH;
    (width - CELL_PADDING - group_gap - USAGE_BAR_GAP - slot)
        .clamp(layout::USAGE_BAR_MIN_WIDTH, USAGE_BAR_MAX_WIDTH)
}

/// Keep the bar aligned before the widest value, including room for the over-limit marker.
fn value_slot(
    shown: SharedString,
    chars: Option<usize>,
    bar: Option<list_usage_bar::Bar>,
    theme: &Theme,
) -> AnyElement {
    let text = div()
        .min_w_0()
        .truncate()
        .child(shown.clone())
        .test_text(shown);
    let Some(chars) = chars else {
        return text.into_any_element();
    };
    let marker = bar.and_then(|bar| bar.level.marker()).map(|marker| {
        div()
            .flex_none()
            .font_semibold()
            .text_color(theme.danger)
            .child(marker)
    });
    div()
        .flex()
        .flex_none()
        // Keep the value beside its bar and leave unused space between metric groups.
        .w(at_base(chars as f32 * CHAR_WIDTH))
        .children(marker)
        .child(text)
        .into_any_element()
}

/// What a cell of `role` keeps before its value for a bar `bar_width` wide and its marker.
fn bar_room(role: ColumnRole, bar_width: f32, usage: list_usage::UsageWidths) -> f32 {
    if list_usage::is_usage(role) && usage.has_bars(role) {
        bar_width + USAGE_BAR_GAP + list_usage::MARKER_CHARS as f32 * CHAR_WIDTH
    } else {
        0.
    }
}

/// A usage bar `width` points wide: the fill is the use, the tick the request, and the end the
/// limit.
fn usage_bar(bar: list_usage_bar::Bar, width: f32, theme: &Theme, id: String) -> impl IntoElement {
    let colour = bar.level.color(theme);
    div()
        .id(SharedString::from(id))
        .test_support()
        .relative()
        .flex_none()
        .w(at_base(width))
        .h(px(6.))
        .rounded(theme.radius)
        .bg(theme.muted)
        .child(
            div()
                .absolute()
                .top_0()
                .left_0()
                .h_full()
                .w(relative(bar.fill))
                .rounded(theme.radius)
                .bg(colour),
        )
        .when_some(bar.tick, |el, tick| {
            el.child(
                div()
                    .absolute()
                    .top(px(-2.))
                    .left(relative(tick))
                    .w(px(1.5))
                    .h(px(10.))
                    .bg(theme.foreground),
            )
        })
}

/// Tabular figures, so digits line up in numeric columns.
pub fn tabular_figures() -> FontFeatures {
    FontFeatures(Arc::new(vec![("tnum".into(), 1)]))
}

/// A short, subtle description of a list's sync state: a green "live" for a healthy watched
/// list, "polled" for APIs that cannot be watched, and the problem otherwise.
fn state_chip(state: &SyncState, feed: Feed, theme: &Theme) -> AnyElement {
    let (text, color, detail) = match state {
        SyncState::Synced if feed == Feed::Poll => (
            "polled",
            theme.muted_foreground,
            Some("This API cannot be watched; it is listed again on an interval.".to_owned()),
        ),
        SyncState::Synced => ("live", theme.success, None),
        SyncState::Idle => ("not watched", theme.muted_foreground, None),
        SyncState::Loading => ("loading", theme.muted_foreground, None),
        SyncState::Reconnecting { error } => ("reconnecting", theme.warning, error.clone()),
        SyncState::RetryingRefusal { error, .. } if state.is_checking_access() => (
            "checking access",
            theme.muted_foreground,
            Some(error.clone()),
        ),
        SyncState::RetryingRefusal { error, .. } => {
            ("reconnecting", theme.warning, Some(error.clone()))
        }
        SyncState::Failed { error, .. } if state.is_no_access() => {
            ("no access", theme.muted_foreground, Some(error.clone()))
        }
        SyncState::Failed { error, .. } => ("failed", theme.danger, Some(error.clone())),
        SyncState::Unavailable => ("unavailable", theme.muted_foreground, None),
    };
    h_flex()
        .id("sync-state")
        .test_support()
        .gap_1()
        .flex_shrink(1.)
        .min_w(px(20.))
        .overflow_hidden()
        .text_xs()
        .text_color(color)
        .child(super::theme::status_dot(color, true))
        .child(div().min_w_0().truncate().child(text))
        .tooltip(move |window, cx| {
            Tooltip::new(detail.clone().unwrap_or_else(|| text.to_owned())).build(window, cx)
        })
        .into_any_element()
}

/// What a signed-out member's chip says instead of its sync state. Clicking it signs in.
fn sign_in_chip(theme: &Theme) -> AnyElement {
    h_flex()
        .id("sync-state")
        .gap_1()
        .flex_none()
        .text_xs()
        .text_color(theme.warning)
        .child(super::theme::status_dot(theme.warning, true))
        .child("Sign-in needed")
        .tooltip(|window, cx| Tooltip::new("Click to sign in").build(window, cx))
        .into_any_element()
}

/// Where the menu of row `ix` opens from the keyboard. `shown` is the table as the pane shows
/// it (its left edge stays put when the columns are scrolled sideways, while the `rows` inside
/// it move with them), `scrolled` how far the rows are scrolled up (negative) and `row_height`
/// the height a row is drawn at.
pub(super) fn row_menu_anchor(
    shown: Bounds<Pixels>,
    rows: Bounds<Pixels>,
    scrolled: Pixels,
    ix: usize,
    row_height: Pixels,
) -> Point<Pixels> {
    let top = rows.top().max(shown.top());
    let bottom = rows.bottom().min(shown.bottom());
    let row = (rows.top() + scrolled + row_height * ix as f32)
        .max(top)
        .min(bottom - row_height);
    point(shown.left() + px(32.), row + row_height)
}

impl RowMenuHost for ResourceList {
    /// The row's uid.
    type Row = String;

    fn row_menus(&self) -> &RowMenus<String> {
        &self.row_menus
    }

    fn row_menus_mut(&mut self) -> &mut RowMenus<String> {
        &mut self.row_menus
    }

    fn is_selected_row(&self, uid: &String) -> bool {
        self.selected.as_ref().map(|s| &*s.uid) == Some(uid.as_str())
    }

    fn is_listed_row(&self, uid: &String) -> bool {
        self.rows
            .iter()
            .any(|&ix| &*self.shown.rows[ix as usize].uid == uid.as_str())
    }

    fn rows_focus(&self) -> &FocusHandle {
        &self.focus
    }

    fn row_menu_name(uid: &String) -> String {
        format!("row-menu-{uid}")
    }
}

/// Whether the column is the Status column that sorts by health (matches
/// `flint_core::Column::is_status`).
fn is_status_column(column: &flint_core::Column) -> bool {
    column.role == ColumnRole::Value && column.name.eq_ignore_ascii_case("Status")
}

/// Whether the column is the one that says how the object is doing.
fn is_status(column: &flint_core::Column) -> bool {
    column.role == ColumnRole::NamespaceProblems || is_status_column(column)
}

/// How long a column stays as the pane narrows, lowest left out first. `None` always stays: the
/// columns that tell rows apart, and the one that says how each is doing.
fn keep_rank(column: &flint_core::Column) -> Option<u8> {
    let named = |name: &str| column.name.eq_ignore_ascii_case(name);
    Some(match column.role {
        ColumnRole::Name | ColumnRole::Namespace => return None,
        _ if is_status(column) => return None,
        ColumnRole::Ready => 5,
        _ if named("Ready") => 5,
        _ if named("Restarts") => 4,
        ColumnRole::Age => 3,
        role if list_usage::is_usage(role) => 2,
        _ if column.priority == 0 => 1,
        _ => 0,
    })
}

/// Fits the drawn columns into `room`, so the list beside an open detail never scrolls sideways.
/// `mins` are the least widths of Name, Namespace and Status. Columns are left out by
/// [`keep_rank`], the rightmost of equals first, except the one `sorted` names: hiding it would
/// reorder the rows. They leave while Status still has its whole text. Then Namespace, Status and
/// Name narrow to their minimums, and a pane still too small shrinks every column but `cluster`,
/// a set's Cluster column, in proportion.
/// Cut names stay whole in their tooltips.
fn fit_beside_detail(
    drawn: &mut Vec<(usize, f32)>,
    columns: &[flint_core::Column],
    room: f32,
    mins: [f32; 3],
    cluster: Option<usize>,
    sorted: impl Fn(usize) -> bool,
) {
    let [name_min, namespace_min, status_min] = mins;
    let least = |i: usize, width: f32| match columns[i].role {
        ColumnRole::Name => width.min(name_min),
        ColumnRole::Namespace => width.min(namespace_min),
        _ if is_status(&columns[i]) => width.min(status_min),
        _ => width,
    };
    loop {
        let status_whole: f32 = drawn
            .iter()
            .map(|&(i, w)| {
                if is_status(&columns[i]) {
                    w
                } else {
                    least(i, w)
                }
            })
            .sum();
        if status_whole <= room {
            break;
        }
        let next = drawn
            .iter()
            .enumerate()
            .filter(|&(_, &(i, _))| !sorted(i))
            .filter_map(|(at, &(i, _))| Some((keep_rank(&columns[i])?, std::cmp::Reverse(at))))
            .min();
        let Some((_, std::cmp::Reverse(at))) = next else {
            break;
        };
        drawn.remove(at);
    }
    let narrows: [&dyn Fn(&flint_core::Column) -> bool; 3] =
        [&|c| c.role == ColumnRole::Namespace, &is_status, &|c| {
            c.role == ColumnRole::Name
        }];
    for narrow in narrows {
        let over = drawn.iter().map(|(_, w)| w).sum::<f32>() - room;
        if over <= 0. {
            return;
        }
        if let Some((i, width)) = drawn.iter_mut().find(|(i, _)| narrow(&columns[*i])) {
            *width = (*width - over).max(least(*i, *width));
        }
    }
    let total: f32 = drawn.iter().map(|(_, w)| w).sum();
    if total > room {
        // The Cluster column is at its least already: narrower, two clusters could read the
        // same. It gives way only past half the pane.
        let kept = drawn
            .iter()
            .find(|&&(i, _)| cluster == Some(i))
            .map_or(0., |&(_, width)| width.min(room.max(0.) / 2.));
        let others: f32 = drawn
            .iter()
            .filter(|&&(i, _)| cluster != Some(i))
            .map(|(_, w)| w)
            .sum();
        let scale = (room.max(0.) - kept) / others.max(1.);
        for (i, width) in drawn.iter_mut() {
            *width = if cluster == Some(*i) {
                kept
            } else {
                *width * scale
            };
        }
    }
}

/// The thickness of a scrollbar track. The rows keep this much free on their right, so the bar
/// never covers a right-aligned value, and the vertical bar stops this far above the bottom.
const SCROLLBAR_TRACK: f32 = 12.;

/// How far Left and Right scroll a list sideways, in points.
const KEY_SCROLL_STEP: f32 = 120.;

impl ResourceList {
    /// Left and Right scroll the table sideways while the rows (not the filter) have focus.
    fn scroll_sideways(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.focus.is_focused(window) && scroll_by_key(&self.hscroll, &event.keystroke) {
            cx.stop_propagation();
            cx.notify();
        }
    }
}

/// Scrolls `table` sideways for a plain Left or Right. Whether `keystroke` was one.
fn scroll_by_key(table: &ScrollHandle, keystroke: &Keystroke) -> bool {
    let step = match keystroke.key.as_str() {
        _ if keystroke.modifiers.modified() => return false,
        "left" => KEY_SCROLL_STEP,
        "right" => -KEY_SCROLL_STEP,
        _ => return false,
    };
    let mut offset = table.offset();
    offset.x = (offset.x + px(step)).clamp(-table.max_offset().x, px(0.));
    table.set_offset(offset);
    true
}

/// Keep both tracks on the pane edge even when the row canvas extends past it.
fn list_scrollbars(
    horizontal: &ScrollHandle,
    vertical: &UniformListScrollHandle,
) -> impl IntoElement {
    div()
        .absolute()
        .inset_0()
        .child(
            div()
                .absolute()
                .inset_0()
                .top(at_base(COLUMN_HEADER_HEIGHT))
                // Leave the corner to the horizontal bar.
                .bottom(px(SCROLLBAR_TRACK))
                .child(
                    Scrollbar::vertical(vertical)
                        .id("list-vscrollbar")
                        .mode(ScrollbarMode::Hover)
                        .viewport_from_layout(),
                ),
        )
        .child(
            Scrollbar::horizontal(horizontal)
                .id("list-hscrollbar")
                .mode(ScrollbarMode::Always)
                .viewport_from_layout(),
        )
}

impl Render for ResourceList {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.drawn_since_tick = true;
        // Column widths are laid out at the default text size and drawn scaled with the text.
        self.zoom = text_size::zoom(window);
        let available = self.width_probe.available(self.zoom);
        self.laid_out_width = available;
        self.drawn = self.layout(available);
        self.why = self.find_why();
        let subject = UsageSubject::of(&self.kind)
            .filter(|subject| subject.need().is_some() && self.usage_fits(available));
        self.usage_interest.show(&self.core, &self.cluster, subject);
        self.resort_if_drawn_changed(cx);
        let total_width: f32 = self.drawn.iter().map(|(_, w)| w).sum();
        let open_menu = row_menu::drawn_row_menu(self, window, cx);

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
                                .min_w(at_base(total_width + SCROLLBAR_TRACK))
                                .child(self.render_header(theme, cx))
                                .child(
                                    uniform_list(
                                        "rows",
                                        self.rows.len(),
                                        cx.processor(Self::render_rows),
                                    )
                                    .track_scroll(&self.scroll)
                                    .flex_1()
                                    .text_sm()
                                    // Observed: the rows' own viewport, below the header.
                                    .test_support(),
                                ),
                        )
                        // Observed: automation presses a row wider than the pane where it is
                        // in view, inside this viewport.
                        .test_support(),
                )
                .child(list_scrollbars(&self.hscroll, &self.scroll))
                .into_any_element(),
        };
        // The rows have focus (not the filter): ringed, as Tab between panes shows (UP-33).
        let focused = self.focus.is_focused(window);
        v_flex()
            .id("resource-list")
            .key_context(CONTEXT)
            .track_focus(&self.focus)
            .map(|el| Self::register_actions(el, cx))
            .on_key_down(cx.listener(Self::scroll_sideways))
            .size_full()
            .min_w_0()
            .relative()
            .child(self.width_probe.element())
            .child(self.render_toolbar(theme, cx))
            .children(self.banners(theme))
            .child(body)
            .children(self.selected_reason(theme))
            .when(focused, |el| {
                el.child(
                    super::theme::pane_focus_ring(theme)
                        .id("list-focus-ring")
                        .test_support(),
                )
            })
            .children(open_menu)
    }
}

/// Pressing a row for its menu, at a window position.
pub(super) type RowPress = Rc<dyn Fn(Point<Pixels>, &mut Window, &mut App)>;

/// A finger has no right button: a long press on the row opens its menu too.
pub(super) fn long_press_area(press: RowPress) -> impl IntoElement {
    canvas(
        |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
        move |_, hitbox, window, _| {
            window.on_mouse_event(move |event: &LongPressEvent, phase, window, cx| {
                if phase.bubble()
                    && event.phase == TouchPhase::Started
                    && !window.default_prevented()
                    && hitbox.is_hovered(window)
                {
                    window.prevent_default();
                    press(event.start_position, window, cx);
                }
            });
        },
    )
    .absolute()
    .size_full()
}

#[path = "list_actions.rs"]
mod actions;

#[path = "list_managed.rs"]
mod managed;

#[path = "list_layout.rs"]
mod layout;
pub(in crate::ui) use layout::text_cells;

#[path = "list_pinned.rs"]
mod pinned;

#[cfg_attr(
    not(test),
    allow(dead_code, reason = "opening a combined list is wired in later")
)]
#[path = "list_combined.rs"]
pub mod combined;

#[path = "list_problems.rs"]
pub(in crate::ui) mod problems;

#[cfg(test)]
#[path = "list_problems_tests.rs"]
mod problems_tests;

#[cfg(any(test, feature = "automation"))]
#[path = "list_state.rs"]
mod state;

#[cfg(test)]
#[path = "list_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "list_ready_tests.rs"]
mod ready_tests;

#[cfg(test)]
#[path = "list_namespace_tests.rs"]
mod namespace_tests;
