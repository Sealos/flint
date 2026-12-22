//! Compare an object across clusters (#449): one column per cluster, named exactly, with the
//! fields that differ. Strictly read-only.
//!
//! Reads go through [`CoreHandle::fetch_pinned_object`]: one GET on a connection that already
//! exists, so a cluster in the background can't launch a credential command from here (it shows
//! as unavailable). Each column stays on the definition it opened on ([`ReadPin`]): a paused or
//! re-pointed cluster is not asked, and what a re-pointed one answered is dropped.
//! The comparison itself is [`flint_core::compare`].

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use flint_core::compare::{
    CompareOptions, CompareRow, CompareTarget, Comparison, FieldValue, ReadThrough, RowState,
    SideHealth, SideRead, SideState, compare,
};
use flint_core::display::{ClusterNames, single_line};
use flint_core::handle::ReadPin;
use flint_core::read::KindId;
use flint_core::{ClusterSummary, ConnectionState, CoreHandle, ObjectDetail};
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::{Scrollbar, ScrollbarMode};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use jiff::Timestamp;
use serde::Deserialize;

use super::clusters::ClustersModel;
use super::dock::{DockItem, TabKey};
use super::dock_model::TabStatus;
use super::object::MASK;
use super::registry::{self, Bind};
use super::text_size::at_base;
#[cfg(any(test, feature = "automation"))]
use super::view_state::TabStatusState;

#[path = "compare_copy.rs"]
mod copy;
#[path = "compare_detail.rs"]
mod detail;
#[path = "compare_reopen.rs"]
mod reopen;
#[path = "compare_text.rs"]
mod text;

pub use detail::DetailModel;
use reopen::ColumnNote;
pub use reopen::ReopenCompareColumn;
use text::{read_text, verdict_text};

actions!(
    compare,
    [
        /// Compare the selected object across the connected clusters, in a dock tab.
        OpenCompare,
        /// Read the compared object again on every cluster.
        RefreshCompare,
        /// Show or hide the fields that match.
        ToggleCompareSame,
        /// Include or ignore the fields each cluster assigns for itself.
        ToggleCompareVolatile,
        /// Compare or ignore the object's status.
        ToggleCompareStatus,
        /// Copy the differing fields with their clusters, as Markdown.
        CopyComparison,
        /// Move to the next field of the comparison.
        SelectNextCompareRow,
        /// Move to the previous field of the comparison.
        SelectPreviousCompareRow,
        /// Read the selected field's path and values in full, or close them.
        ToggleCompareRow,
        /// Close the field read in full.
        CollapseCompareRow,
        /// Copy the selected field's full path.
        CopyComparePath,
        /// Scroll the field read in full, or the fields, up by a page.
        PageUpCompareField,
        /// Scroll the field read in full, or the fields, down by a page.
        PageDownCompareField,
        /// Go to the start of the field read in full, or to the first field.
        ScrollToCompareFieldStart,
        /// Go to the end of the field read in full, or to the last field.
        ScrollToCompareFieldEnd
    ]
);

/// Read one field in full, as clicking its row does; again closes it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Action)]
#[action(namespace = compare, no_json)]
#[serde(deny_unknown_fields)]
pub struct SelectCompareRow {
    pub path: String,
}

/// Copy the selected field's full value on one cluster.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Action)]
#[action(namespace = compare, no_json)]
#[serde(deny_unknown_fields)]
pub struct CopyCompareValue {
    pub cluster: String,
}

/// Compare one exact object across the connected clusters: what a row's menu opens, so it stays
/// that row's object whatever gets selected while the menu is open.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Action)]
#[action(namespace = compare, no_json)]
#[serde(deny_unknown_fields)]
pub struct CompareObject {
    /// A problem menu names both its row and the healthy peer. Rechecked on dispatch.
    #[serde(skip)]
    pub problem: Option<(String, String)>,
    pub cluster: String,
    /// `plural`, or `plural.group`.
    pub kind: String,
    #[serde(default)]
    pub namespace: Option<String>,
    pub name: String,
}

impl CompareObject {
    pub fn target(&self) -> CompareTarget {
        let (plural, group) = self.kind.split_once('.').unwrap_or((&self.kind, ""));
        CompareTarget {
            kind: KindId::new(group, plural),
            namespace: self.namespace.clone(),
            name: self.name.clone(),
        }
    }
}

/// The key context of the compare view.
pub const COMPARE_VIEW: &str = "Compare";
/// Why a paused cluster is not read.
pub const PAUSED: &str = "paused while its kubeconfig can't be confirmed";
/// Why a cluster that left kubeconfig is not read.
const REMOVED: &str = "no longer in kubeconfig";
/// Marks a column whose cluster was disconnected after its read.
const DISCONNECTED: &str = "disconnected";
/// Why a column's cluster is not read, and what it read is dropped.
pub const CHANGED: &str = "its connection changed since this comparison opened";
/// [`CHANGED`] as a header draws it: the line under it says the rest, in a dock short of room.
const CHANGED_SHORT: &str = "its connection changed";
/// Why there is nothing to compare with.
pub const NO_OTHER_CLUSTER: &str = "no other cluster is connected";
/// Why there is nothing in the open set to compare with.
pub const NO_OTHER_SET_MEMBER: &str = "no other member of this set is connected";
/// Why a member that left the open set is not compared: it may now be another server.
pub const LEFT_SET: &str = "this cluster has left the set";

/// A row's height.
const ROW_HEIGHT: f32 = 24.;
/// The field path column's width at the default text size.
const PATH_WIDTH: f32 = 280.;
/// The narrowest a cluster's column gets, at the default text size: more clusters than fit
/// scroll sideways beside the field column.
const CELL_WIDTH: f32 = 180.;
/// The space between columns, at the default text size (`gap_3`).
const CELL_GAP: f32 = 11.25;
/// How often the age of the read is looked at.
const AGE_TICK: Duration = Duration::from_secs(1);
/// The height of the sideways scrollbar under the rows.
const SCROLLBAR_HEIGHT: f32 = 14.;
/// The longest value drawn in a cell, in characters. The comparison uses the whole value.
const MAX_VALUE_CHARS: usize = 200;
/// What a cell says for a field the object does not set.
pub const NOT_SET: &str = "not set";
/// What a cell and a header say for a cluster without the object.
pub const MISSING: &str = "Missing";
/// What a cell says when a cluster could not be read.
pub const UNAVAILABLE: &str = "Unavailable";
/// What a cell and a header say while a cluster's answer is on its way.
pub const READING: &str = "Reading…";
/// What a header and the verdict say while a refresh keeps the last answers on screen.
pub const READING_AGAIN: &str = "Reading again…";
/// Marks a row whose values differ, and the values unlike most.
pub const DIFFERS: &str = "≠";
/// What the marker says of a value: see [`CompareRow::outliers`].
const UNLIKE: &str = "unlike the most common value";
/// The width of the marker's column, at the default text size.
const MARK_WIDTH: f32 = 12.;

/// One cluster's column header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SideHeader {
    /// The cluster, told from every other ([`ClusterNames::exact`]).
    pub name: String,
    /// As drawn: a long reason is cut.
    pub status: String,
    /// The status with its whole reason.
    pub full: String,
    pub problem: bool,
    /// What it says of the cluster's connection.
    pub note: ColumnNote,
}

impl SideHeader {
    /// The column in words, with nothing cut.
    fn label(&self) -> String {
        let mut label = format!("{}: {}", self.name, self.full);
        if let Some((_, server)) = &self.note.server {
            label.push_str(&format!(". {server}"));
        }
        if let Some(Err(why)) = &self.note.reopen {
            label.push_str(&format!(" {why}"));
        }
        label
    }
}

/// How a cell is told from its neighbours.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CellMark {
    /// Unlike the most common value ([`CompareRow::outliers`]).
    pub outlier: bool,
    /// Stands for no value: not set, missing, or not read.
    pub absent: bool,
}

/// What the body says when no row is listed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmptyBody {
    pub text: String,
    /// The label of the button that lists the fields held back, if there are any.
    pub show: Option<&'static str>,
}

/// One row as drawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowModel {
    /// Which of the comparison's rows this is.
    pub source: usize,
    pub path: String,
    pub cells: Vec<String>,
    pub marks: Vec<CellMark>,
    pub state: RowState,
    /// The row in words: its field, how it compares, and each cluster with its value.
    pub label: String,
}

/// What the view draws, built without a window.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompareModel {
    pub title: String,
    pub verdict: String,
    pub headers: Vec<SideHeader>,
    pub rows: Vec<RowModel>,
    /// How old the read is, once no cluster is being read ([`text::read_text`]).
    pub read: Option<String>,
    /// Says that connected clusters are not among the columns.
    pub left_out: Option<String>,
    /// Stands in place of the rows when there are none.
    pub empty: Option<EmptyBody>,
}

impl CompareModel {
    pub fn new(
        target: &CompareTarget,
        clusters: &[String],
        names: &ClusterNames,
        comparison: &Comparison,
        show_same: bool,
    ) -> Self {
        let headers: Vec<SideHeader> = clusters
            .iter()
            .zip(&comparison.sides)
            .enumerate()
            .map(|(ix, (cluster, side))| {
                header(names.exact(cluster), side, comparison.health.get(ix), None)
            })
            .collect();
        let rows: Vec<RowModel> = comparison
            .rows
            .iter()
            .enumerate()
            .filter(|(_, row)| {
                show_same || !matches!(row.state, RowState::Same | RowState::NotCompared)
            })
            .map(|(source, row)| row_model(source, row, &comparison.sides, &headers))
            .collect();
        let empty = rows
            .is_empty()
            .then(|| text::empty_body(comparison, &headers));
        Self {
            title: title(target),
            verdict: verdict_text(comparison),
            headers,
            rows,
            read: None,
            left_out: None,
            empty,
        }
    }

    /// Says on each column whose cluster is held back that what it shows was read before.
    fn mark_old(&mut self, held: &[Option<&'static str>], comparison: &Comparison) {
        for (ix, (header, why)) in self.headers.iter_mut().zip(held).enumerate() {
            let Some(side) = comparison.sides.get(ix) else {
                continue;
            };
            let name = std::mem::take(&mut header.name);
            *header = self::header(name, side, comparison.health.get(ix), *why);
        }
    }

    /// Says that the clusters are being read again and that what is shown is their last answer.
    /// One that is `held` back is not read again, and keeps saying why.
    fn mark_reading_again(&mut self, held: &[Option<&'static str>]) {
        self.verdict = format!("{READING_AGAIN} What is shown is from the last read.");
        for (header, held) in self.headers.iter_mut().zip(held) {
            if held.is_some() {
                continue;
            }
            for status in [&mut header.status, &mut header.full] {
                *status = match status.as_str() {
                    // It has no last answer.
                    READING => continue,
                    "Read" => READING_AGAIN.to_owned(),
                    last => format!("{READING_AGAIN} Last answer: {last}"),
                };
            }
        }
    }
}

fn title(target: &CompareTarget) -> String {
    let name = single_line(&target.name);
    let kind = single_line(target.kind.as_str());
    match &target.namespace {
        Some(namespace) => format!("{kind} {}/{name}", single_line(namespace)),
        None => format!("{kind} {name}"),
    }
}

/// `held`: why the column's cluster is not read now ([`column_held`]).
fn header(
    name: String,
    side: &SideState,
    health: Option<&SideHealth>,
    held: Option<&str>,
) -> SideHeader {
    let old = match held {
        Some(PAUSED) => Some("before its cluster was paused"),
        Some(REMOVED) => Some("before its cluster left kubeconfig"),
        Some(DISCONNECTED) => Some("before its cluster disconnected"),
        _ => None,
    };
    let (mut status, mut problem) = match (side, old) {
        (SideState::Reading, _) => (READING.to_owned(), false),
        (SideState::Present, None) => ("Read".to_owned(), false),
        (SideState::Present, Some(old)) => (format!("Read {old}"), true),
        (SideState::Missing, None) => (MISSING.to_owned(), true),
        (SideState::Missing, Some(old)) => (format!("{MISSING}, read {old}"), true),
        (SideState::Unavailable(why), _) if why == CHANGED => {
            (format!("{UNAVAILABLE}: {CHANGED_SHORT}"), true)
        }
        (SideState::Unavailable(why), _) => (format!("{UNAVAILABLE}: {}", cut(&reason(why))), true),
    };
    if let Some(health) = health.and_then(text::health_text) {
        status = format!("{status} · {health}");
        problem = true;
    }
    SideHeader {
        name,
        full: match side {
            SideState::Unavailable(why) => format!("{UNAVAILABLE}: {}", reason(why)),
            _ => status.clone(),
        },
        status,
        problem,
        note: ColumnNote::default(),
    }
}

/// Why a cluster could not be read, whole and on one line. The core hid what an error may hold
/// already; a reason this long is hidden once more before it is shown.
fn reason(why: &str) -> String {
    single_line(&flint_core::redact::hide_server_credentials(why))
}

fn row_model(
    source: usize,
    row: &CompareRow,
    sides: &[SideState],
    headers: &[SideHeader],
) -> RowModel {
    let path = single_line(&row.path);
    let cells: Vec<String> = row
        .values
        .iter()
        .zip(sides)
        .map(|(value, side)| cell_text(value, side, &row.values))
        .collect();
    let marks: Vec<CellMark> = row
        .outliers(sides)
        .into_iter()
        .zip(&row.values)
        .map(|(outlier, value)| CellMark {
            outlier,
            absent: !matches!(value, FieldValue::Value(_) | FieldValue::Hidden),
        })
        .collect();
    let state = match row.state {
        RowState::Differs => "differs",
        RowState::Same => "matches",
        RowState::Hidden => "hidden, not compared",
        RowState::NotCompared => "not compared",
    };
    let spoken: Vec<String> = headers
        .iter()
        .zip(&cells)
        .zip(&marks)
        .map(|((header, cell), mark)| {
            let unlike = if mark.outlier {
                format!(" ({UNLIKE})")
            } else {
                String::new()
            };
            format!("{}: {cell}{unlike}", header.name)
        })
        .collect();
    RowModel {
        source,
        label: format!("{path}, {state}. {}", spoken.join("; ")),
        path,
        cells,
        marks,
        state: row.state,
    }
}

/// A set value as text, whole, told apart from the others of its `row`: text that reads like
/// another cluster's number, boolean or null is quoted, and so is text of no more than spaces.
fn value_shown<'a>(value: &'a FieldValue, row: &[FieldValue]) -> Option<Cow<'a, str>> {
    let text = detail::value_text(value)?;
    let is_text =
        |value: &FieldValue| matches!(value, FieldValue::Value(serde_json::Value::String(_)));
    let ambiguous = is_text(value)
        && (text.chars().all(|c| c == ' ')
            || row.iter().any(|other| {
                !is_text(other) && detail::value_text(other).is_some_and(|other| other == text)
            }));
    Some(if ambiguous {
        Cow::Owned(format!("\"{text}\""))
    } else {
        text
    })
}

/// What the cell of `value`, one of `row`'s, says.
fn cell_text(value: &FieldValue, side: &SideState, row: &[FieldValue]) -> String {
    match value {
        FieldValue::Unknown if *side == SideState::Reading => READING.to_owned(),
        FieldValue::Value(_) => shown(&value_shown(value, row).unwrap_or_default()),
        FieldValue::Hidden => MASK.to_owned(),
        FieldValue::NotSet => NOT_SET.to_owned(),
        FieldValue::NoObject => MISSING.to_owned(),
        FieldValue::Unknown => UNAVAILABLE.to_owned(),
    }
}

/// `text` on one line and bounded. A cut value says how long it was, so two values that differ
/// only past the cut don't read as a mistake in the row's state.
fn shown(text: &str) -> String {
    let total = text.chars().count();
    if total <= MAX_VALUE_CHARS {
        return single_line(text);
    }
    let start: String = text.chars().take(MAX_VALUE_CHARS).collect();
    format!("{}… ({total} characters)", single_line(&start))
}

/// `line`, already on one line, cut to the length of a cell.
fn cut(line: &str) -> String {
    match line.char_indices().nth(MAX_VALUE_CHARS) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None => line.to_owned(),
    }
}

/// A column's cluster name, wrapped rather than cut: names that differ only at the end (two ARNs)
/// would otherwise clip to the same text in a narrow window.
fn side_name(name: &str) -> Div {
    div().w_full().whitespace_normal().child(name.to_owned())
}

/// `clusters` once each, in order.
fn distinct(clusters: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    clusters
        .into_iter()
        .filter(|cluster| seen.insert(cluster.clone()))
        .collect()
}

fn is_connected(cluster: &ClusterSummary) -> bool {
    matches!(cluster.state, ConnectionState::Connected(_))
}

/// The clusters an object can be compared across: the open set's current members when comparing
/// from inside a set, otherwise every cluster in kubeconfig.
#[derive(Debug, Clone)]
pub struct CompareCandidates<'a> {
    pub clusters: Cow<'a, [ClusterSummary]>,
    /// The open set's current members, when the comparison is kept inside it.
    pub scope: Option<Vec<String>>,
}

impl CompareCandidates<'_> {
    /// The columns for an object on `origin`.
    pub fn columns(&self, origin: &str) -> Vec<String> {
        compare_clusters(origin, &self.clusters)
    }

    /// Whether an object on `origin` can be compared now: `Err` says why not.
    pub fn can_compare(&self, origin: &str) -> Result<(), String> {
        match &self.scope {
            Some(members) if !members.iter().any(|m| m == origin) => Err(LEFT_SET.to_owned()),
            scope => can_compare_in(origin, &self.clusters, scope.is_some()),
        }
    }

    /// Whether a cluster other than `origin` could be compared with now.
    pub fn has_other(&self, origin: &str) -> bool {
        has_other_cluster(origin, &self.clusters)
    }
}

/// Narrows `clusters` to `set_members`, the current members of the open set that admitted
/// `origin`; `None` when no set did, which keeps all. An `origin` missing from them has left.
pub fn candidates<'a>(
    clusters: &'a [ClusterSummary],
    set_members: Option<&[&str]>,
) -> CompareCandidates<'a> {
    let Some(members) = set_members else {
        return CompareCandidates {
            clusters: Cow::Borrowed(clusters),
            scope: None,
        };
    };
    CompareCandidates {
        clusters: clusters
            .iter()
            .filter(|c| members.contains(&c.info.name.as_str()))
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        scope: Some(members.iter().map(|&m| m.to_owned()).collect()),
    }
}

/// The columns for an object on `origin`: it first, then every other connected cluster, and the
/// paused ones, which show why they were not read rather than disappear.
pub fn compare_clusters(origin: &str, clusters: &[ClusterSummary]) -> Vec<String> {
    std::iter::once(origin.to_owned())
        .chain(
            clusters
                .iter()
                .filter(|c| c.info.name != origin && (c.paused || is_connected(c)))
                .map(|c| c.info.name.clone()),
        )
        .collect()
}

fn can_compare_in(origin: &str, clusters: &[ClusterSummary], in_set: bool) -> Result<(), String> {
    if let Some(why) = held_back(origin, clusters) {
        return Err(format!("this cluster is {why}"));
    }
    if !clusters
        .iter()
        .any(|c| c.info.name == origin && is_connected(c))
    {
        return Err("this cluster is not connected".to_owned());
    }
    if has_other_cluster(origin, clusters) {
        Ok(())
    } else if in_set {
        Err(NO_OTHER_SET_MEMBER.to_owned())
    } else {
        Err(NO_OTHER_CLUSTER.to_owned())
    }
}

/// Whether a cluster other than `origin` could be compared with now.
pub fn has_other_cluster(origin: &str, clusters: &[ClusterSummary]) -> bool {
    clusters
        .iter()
        .any(|c| c.info.name != origin && !c.paused && is_connected(c))
}

/// `why` a comparison did not open, as one sentence.
pub fn refused(why: &str) -> String {
    format!(
        "Can't compare this object: {}.",
        why.trim_end().trim_end_matches('.')
    )
}

/// Why `cluster` must not be sent a read, if so. Checked before every read: the core refuses
/// these too, and this keeps the request from being made at all.
pub fn held_back(cluster: &str, clusters: &[ClusterSummary]) -> Option<&'static str> {
    match clusters.iter().find(|c| c.info.name == cluster) {
        Some(c) if c.paused => Some(PAUSED),
        Some(_) => None,
        None => Some(REMOVED),
    }
}

/// Why column `cluster`, opened at `pin`, must not be read now. A pause comes first: while the
/// server shown may be a fallback, it says nothing yet about the context having moved.
fn column_held(
    cluster: &str,
    pin: Option<&ReadPin>,
    clusters: &[ClusterSummary],
) -> Option<&'static str> {
    held_back(cluster, clusters).or_else(|| {
        let now = clusters.iter().find(|c| c.info.name == cluster)?;
        (pin != Some(&now.read_pin())).then_some(CHANGED)
    })
}

/// Each of `columns` as its cluster is now.
fn column_pins(columns: &[String], clusters: &[ClusterSummary]) -> Vec<Option<ReadPin>> {
    columns
        .iter()
        .map(|column| {
            clusters
                .iter()
                .find(|c| c.info.name == *column)
                .map(ClusterSummary::read_pin)
        })
        .collect()
}

/// Each of `columns` with the server it is pinned to.
fn servers<'a>(
    columns: &'a [String],
    pins: &'a [Option<ReadPin>],
) -> impl Iterator<Item = (String, Option<String>)> + 'a {
    (columns.iter().zip(pins))
        .map(|(column, pin)| (column.clone(), pin.as_ref().and_then(|p| p.server.clone())))
}

/// Names told from the current contexts and from `columns`, which may have left kubeconfig.
fn column_names(
    columns: &[String],
    clusters: &[ClusterSummary],
    custom: &std::collections::BTreeMap<String, String>,
) -> ClusterNames {
    let all = distinct(
        clusters
            .iter()
            .map(|c| c.info.name.clone())
            .chain(columns.iter().cloned())
            .collect(),
    );
    ClusterNames::new(all.iter().map(String::as_str), custom)
}

/// Compares `target` on `clusters`. Open it with [`CompareView::new`].
pub struct CompareView {
    core: CoreHandle,
    source: Entity<ClustersModel>,
    /// The cluster the comparison was opened from: the tab belongs to it.
    origin: String,
    target: CompareTarget,
    clusters: Vec<String>,
    /// What each column's cluster was when it opened. `None`: it was not in kubeconfig.
    pins: Vec<Option<ReadPin>>,
    /// The server each cluster was on when it first became a column.
    opened_on: HashMap<String, Option<String>>,
    /// What the columns say of their clusters' connections, as drawn.
    notes: Vec<ColumnNote>,
    /// The set members the columns were chosen among ([`CompareCandidates::scope`]).
    scope: Option<Vec<String>>,
    /// The members a comparison opened now would be kept to, which the workspace keeps current.
    members: Option<Vec<String>>,
    /// A problem's cluster beside its healthy peer, which is read through its kept feed alone.
    problem_pair: bool,
    names: ClusterNames,
    reads: Vec<SideRead>,
    /// The last answers, still compared and shown while a refresh reads every cluster again,
    /// until the new comparison is ready.
    kept: Option<Vec<SideRead>>,
    options: CompareOptions,
    show_same: bool,
    comparison: Arc<Comparison>,
    model: CompareModel,
    focus: FocusHandle,
    scroll: UniformListScrollHandle,
    /// The sideways scroll of the cluster columns, shared by the headers and every row.
    hscroll: ScrollHandle,
    /// The path of the row the keyboard is on, as drawn.
    cursor: Option<String>,
    /// The cursor's row is read in full.
    expanded: bool,
    detail: Option<DetailModel>,
    detail_scroll: ScrollHandle,
    /// Why each column's answer is from before now, as the columns mark it ([`Self::marks`]).
    marked: Vec<Option<&'static str>>,
    /// When each column's object, or its absence, was read.
    read_at: Vec<Option<ReadAt>>,
    /// Whether each column's own cluster was connected when its read was sent. `false` for a
    /// kept feed's, which answers for a cluster that isn't.
    asked_connected: Vec<bool>,
    /// One per cluster, replaced on each refresh, which drops the reads still running.
    fetches: Vec<Task<()>>,
    rebuild: Option<Task<()>>,
    _ages: Task<()>,
    _source: Subscription,
}

/// When an answer arrived, on both clocks: the app's stands still while the computer sleeps,
/// and the wall clock can be set back.
#[derive(Debug, Clone, Copy)]
struct ReadAt {
    /// The cluster was connected when it was asked ([`CompareView::asked_connected`]).
    connected: bool,
    ran: Instant,
    wall: Timestamp,
}

impl ReadAt {
    fn age(self, now: Instant) -> u64 {
        let wall = Timestamp::now().duration_since(self.wall).as_secs();
        now.saturating_duration_since(self.ran)
            .as_secs()
            .max(u64::try_from(wall).unwrap_or(0))
    }
}

/// A comparison of `clusters` clusters before any has answered.
fn all_reading(clusters: usize) -> Comparison {
    Comparison {
        sides: vec![SideState::Reading; clusters],
        ..Comparison::default()
    }
}

impl CompareView {
    /// Reads `target` on `origin` and each of `clusters` and compares them, naming each column
    /// with `source`'s [`ClusterNames`] and following its renames and pauses.
    pub fn new(
        source: Entity<ClustersModel>,
        origin: String,
        target: CompareTarget,
        clusters: Vec<String>,
        problem_pair: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let clusters = distinct(clusters);
        let (core, names, pins) = {
            let model = source.read(cx);
            (
                model.core().clone(),
                column_names(&clusters, &model.clusters, &model.settings.cluster_names),
                column_pins(&clusters, &model.clusters),
            )
        };
        let observed = cx.observe(&source, |view, _, cx| view.clusters_changed(cx));
        let mut view = Self {
            core,
            source,
            origin,
            _source: observed,
            target,
            reads: vec![SideRead::Reading; clusters.len()],
            kept: None,
            comparison: Arc::new(all_reading(clusters.len())),
            opened_on: servers(&clusters, &pins).collect(),
            notes: Vec::new(),
            clusters,
            pins,
            scope: None,
            members: None,
            problem_pair,
            names,
            options: CompareOptions::default(),
            show_same: false,
            model: CompareModel::default(),
            focus: cx.focus_handle(),
            scroll: UniformListScrollHandle::new(),
            hscroll: ScrollHandle::new(),
            cursor: None,
            expanded: false,
            detail: None,
            detail_scroll: ScrollHandle::new(),
            marked: Vec::new(),
            read_at: Vec::new(),
            asked_connected: Vec::new(),
            fetches: Vec::new(),
            rebuild: None,
            _ages: cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(AGE_TICK).await;
                    if this.update(cx, |view, cx| view.tick_age(cx)).is_err() {
                        return;
                    }
                }
            }),
        };
        view.refresh(cx);
        view
    }

    /// Records the scope the columns given to [`Self::new`] were chosen in.
    pub fn scoped(mut self, scope: Option<Vec<String>>) -> Self {
        self.members.clone_from(&scope);
        self.scope = scope;
        self
    }

    /// The cluster the comparison was opened from.
    pub(in crate::ui) fn origin(&self) -> &str {
        &self.origin
    }

    /// The members a comparison opened now would be kept to: what the left-out notice counts.
    pub(in crate::ui) fn set_members(
        &mut self,
        members: Option<Vec<String>>,
        cx: &mut Context<Self>,
    ) {
        if self.members != members {
            self.members = members;
            self.rebuild_model(cx);
        }
    }

    /// The handlers of this view's registered actions.
    pub fn bind_actions<B: Bind<Self>>(bind: B) -> B {
        bind.bind::<RefreshCompare>(|view, _, _, cx| view.refresh(cx))
            .bind::<ToggleCompareSame>(|view, _, _, cx| {
                let show = !view.show_same;
                view.set_show_same(show, cx);
            })
            .bind::<ToggleCompareVolatile>(|view, _, _, cx| {
                let include = !view.options.include_volatile;
                view.set_include_volatile(include, cx);
            })
            .bind::<ToggleCompareStatus>(|view, _, _, cx| {
                let include = !view.options.include_status;
                view.set_include_status(include, cx);
            })
            .bind::<ReopenCompareColumn>(|view, action, _, cx| view.reopen_column(action, cx))
            .bind::<CopyComparison>(|view, _, _, cx| view.copy_comparison(cx))
            .bind::<SelectCompareRow>(|view, action, _, cx| view.select_row(&action.path, cx))
            .bind::<SelectNextCompareRow>(|view, _, _, cx| view.step(1, cx))
            .bind::<SelectPreviousCompareRow>(|view, _, _, cx| view.step(-1, cx))
            .bind::<ToggleCompareRow>(|view, _, window, cx| {
                // Enter on a focused button presses that button.
                if view.focus.contains_focused(window, cx) && !view.focus.is_focused(window) {
                    cx.propagate();
                } else {
                    view.toggle_row(cx);
                }
            })
            .bind::<CollapseCompareRow>(|view, _, window, cx| {
                if view.detail.is_some() {
                    view.expanded = false;
                    view.rebuild_detail(cx);
                    // The Close button that may have had focus is gone.
                    view.focus.focus(window, cx);
                } else {
                    cx.propagate();
                }
            })
            .bind::<PageUpCompareField>(|view, _, _, cx| view.page(-1., cx))
            .bind::<PageDownCompareField>(|view, _, _, cx| view.page(1., cx))
            // Past either end, where scrolling stops.
            .bind::<ScrollToCompareFieldStart>(|view, _, _, cx| view.page(-f32::MAX, cx))
            .bind::<ScrollToCompareFieldEnd>(|view, _, _, cx| view.page(f32::MAX, cx))
            .bind::<CopyComparePath>(|view, _, _, cx| view.copy_path(cx))
            .bind::<CopyCompareValue>(|view, action, _, cx| view.copy_value(&action.cluster, cx))
    }

    /// Scrolls the opened field, or moves over the rows when none is open.
    fn page(&mut self, pages: f32, cx: &mut Context<Self>) {
        if self.detail.is_some() {
            self.scroll_detail(pages, cx);
        } else {
            let height = self.scroll.0.borrow().base_handle.bounds().size.height;
            let rows = (height / at_base(ROW_HEIGHT).to_pixels(cx.theme().font_size)).max(1.);
            // Saturates at either end.
            self.step((rows * pages) as isize, cx);
        }
    }

    /// Whether a cluster is still being read, or what is shown is still from the read before.
    fn is_reading(&self) -> bool {
        self.kept.is_some() || self.reads.iter().any(|r| matches!(r, SideRead::Reading))
    }

    /// Reads every cluster again, except those held back ([`held_back`]). The rows stay until
    /// every cluster has answered, apart from those of a cluster whose connection changed.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let held: Vec<Option<&'static str>> = {
            let known = &self.source.read(cx).clusters;
            self.clusters
                .iter()
                .zip(&self.pins)
                .map(|(cluster, pin)| column_held(cluster, pin.as_ref(), known))
                .collect()
        };
        if !self.reads.iter().any(|r| matches!(r, SideRead::Reading)) {
            let readable = |read: &SideRead| matches!(read, SideRead::Present(_));
            self.kept = (self.reads.iter().any(readable)).then(|| self.reads.clone());
        }
        self.read_at = vec![None; self.clusters.len()];
        self.marked = held.clone();
        for (side, why) in held.iter().enumerate() {
            if *why == Some(CHANGED) {
                self.withdraw(side, CHANGED);
            }
        }
        self.reads = held
            .iter()
            .map(|why| {
                why.map_or(SideRead::Reading, |why| {
                    SideRead::Unavailable(why.to_owned())
                })
            })
            .collect();
        self.asked_connected = {
            let known = &self.source.read(cx).clusters;
            self.clusters
                .iter()
                .map(|cluster| {
                    self.read_through(cluster) != ReadThrough::Kept
                        && known
                            .iter()
                            .any(|c| c.info.name == *cluster && is_connected(c))
                })
                .collect()
        };
        let fetches = self
            .clusters
            .iter()
            .enumerate()
            .map(|(side, cluster)| {
                let Some(pin) = self.pins[side].as_ref().filter(|_| held[side].is_none()) else {
                    return Task::ready(());
                };
                let through = self.read_through(cluster);
                let fetch =
                    (self.core).fetch_compare_object(cluster, pin, self.target.clone(), through);
                cx.spawn(async move |this, cx| {
                    let fetched = fetch.await;
                    let _ = this.update(cx, |view, cx| view.answered(side, fetched, cx));
                })
            })
            .collect();
        self.fetches = fetches;
        self.rebuild_model(cx);
        self.recompare(cx);
    }

    /// Column `side` is read for the first time, beside the others' last answers.
    fn await_first_answer(&mut self, side: usize, cx: &mut Context<Self>) {
        if let Some(kept) = &mut self.kept {
            kept[side] = SideRead::Reading;
        }
        Arc::make_mut(&mut self.comparison).sides[side] = SideState::Reading;
        self.rebuild_model(cx);
        self.recompare(cx);
    }

    /// Drops what cluster `side` answered from everything shown or kept, at once: comparing
    /// again takes a moment, and none of it must be drawn or copied meanwhile.
    fn withdraw(&mut self, side: usize, why: &str) {
        Arc::make_mut(&mut self.comparison).withdraw(side, why);
        if let Some(kept) = &mut self.kept {
            kept[side] = SideRead::Unavailable(why.to_owned());
        }
    }

    /// Which of its clients `cluster` is read through.
    fn read_through(&self, cluster: &str) -> ReadThrough {
        match (self.problem_pair, cluster == self.origin) {
            (false, _) => ReadThrough::Slot,
            (true, true) => ReadThrough::KeptOrSlot,
            (true, false) => ReadThrough::Kept,
        }
    }

    /// The cluster in column `side` answered its read, or could not.
    fn answered(
        &mut self,
        side: usize,
        fetched: Result<Arc<ObjectDetail>, String>,
        cx: &mut Context<Self>,
    ) {
        self.reads[side] = SideRead::from_fetch(&self.target, fetched);
        if matches!(self.reads[side], SideRead::Present(_) | SideRead::Missing) {
            self.read_at[side] = Some(ReadAt {
                connected: self.asked_connected[side],
                ran: cx.background_executor().now(),
                wall: Timestamp::now(),
            });
        }
        // Its cluster may have disconnected while the answer was on its way.
        self.marked = self.marks(cx);
        self.recompare(cx);
    }

    /// Opened again on this object: if a column's cluster has changed, the clusters offered are
    /// not the columns (one connected, disconnected or left), or the comparison is now scoped to
    /// other members, every column takes the clusters as they are now and is read again. A tab
    /// whose columns all still hold is left as it is.
    pub fn reopen(
        &mut self,
        clusters: Vec<String>,
        scope: Option<Vec<String>>,
        problem_pair: bool,
        cx: &mut Context<Self>,
    ) {
        let stale = {
            let known = &self.source.read(cx).clusters;
            self.clusters
                .iter()
                .zip(&self.pins)
                .any(|(c, pin)| column_held(c, pin.as_ref(), known) == Some(CHANGED))
        };
        let clusters = distinct(clusters);
        // The order kubeconfig lists them in is no reason to read again.
        let same = clusters.len() == self.clusters.len()
            && clusters
                .iter()
                .all(|cluster| self.clusters.contains(cluster));
        if !stale && scope == self.scope && self.problem_pair == problem_pair && same {
            return;
        }
        self.members.clone_from(&scope);
        self.scope = scope;
        self.problem_pair = problem_pair;
        self.clusters = clusters;
        self.pins = column_pins(&self.clusters, &self.source.read(cx).clusters);
        for (cluster, server) in servers(&self.clusters, &self.pins) {
            self.opened_on.entry(cluster).or_insert(server);
        }
        // The old columns' answers must not be drawn under the new ones.
        self.comparison = Arc::new(all_reading(self.clusters.len()));
        self.reads = vec![SideRead::Reading; self.clusters.len()];
        self.kept = None;
        self.marked.clear();
        self.read_at.clear();
        self.follow_names(cx);
        self.refresh(cx);
    }

    fn follow_names(&mut self, cx: &mut Context<Self>) {
        let names = {
            let model = self.source.read(cx);
            column_names(
                &self.clusters,
                &model.clusters,
                &model.settings.cluster_names,
            )
        };
        self.set_names(names, cx);
    }

    /// Shows or hides the fields that match.
    pub fn set_show_same(&mut self, show_same: bool, cx: &mut Context<Self>) {
        if self.show_same != show_same {
            self.show_same = show_same;
            self.rebuild_model(cx);
        }
    }

    /// Includes or ignores the fields each cluster assigns for itself.
    pub fn set_include_volatile(&mut self, include_volatile: bool, cx: &mut Context<Self>) {
        if self.options.include_volatile != include_volatile {
            self.options.include_volatile = include_volatile;
            self.recompare(cx);
            cx.notify();
        }
    }

    /// Compares or ignores the status.
    pub fn set_include_status(&mut self, include_status: bool, cx: &mut Context<Self>) {
        if self.options.include_status != include_status {
            self.options.include_status = include_status;
            self.recompare(cx);
            cx.notify();
        }
    }

    /// Whether [`Self::copy_comparison`] has a finished comparison to copy.
    pub(in crate::ui) fn can_copy(&self) -> bool {
        !self.is_reading()
            && !self.comparison.sides.contains(&SideState::Reading)
            // A toggle was changed, and its comparison is not there yet.
            && self.comparison.options == self.options
    }

    /// Puts the comparison on the clipboard as Markdown ([`copy::markdown`]).
    fn copy_comparison(&self, cx: &mut Context<Self>) {
        if !self.can_copy() {
            return;
        }
        let read_at: Vec<_> = (self.read_at.iter())
            .map(|at| Some(at.as_ref()?.wall))
            .collect();
        let left_out = text::not_included_text(self.left_out(cx));
        let text = copy::markdown(&self.model, &self.comparison, &read_at, left_out);
        cx.write_to_clipboard(ClipboardItem::new_string(text));
    }

    /// The cluster names changed (a rename, a reload).
    pub fn set_names(&mut self, names: ClusterNames, cx: &mut Context<Self>) {
        if self.names != names {
            self.names = names;
            self.rebuild_model(cx);
        }
    }

    #[cfg(any(test, feature = "automation"))]
    pub fn model(&self) -> &CompareModel {
        &self.model
    }

    #[cfg(any(test, feature = "automation"))]
    pub fn detail(&self) -> Option<&DetailModel> {
        self.detail.as_ref()
    }

    /// The tab's status and its words: "reading" until every cluster answered or could not,
    /// then how much of it was read. Never "live": nothing follows the object.
    fn read_state(&self) -> (TabStatus, &'static str) {
        if self.is_reading() {
            return (TabStatus::Starting, "reading");
        }
        let unread = self
            .reads
            .iter()
            .filter(|r| matches!(r, SideRead::Unavailable(_)))
            .count();
        let text = match unread {
            0 => "read",
            n if n == self.reads.len() => "not read",
            _ => "read in part",
        };
        (TabStatus::Read, text)
    }

    /// [`Self::read_state`] as automation reports it.
    #[cfg(any(test, feature = "automation"))]
    pub(in crate::ui) fn status_state(&self) -> (TabStatusState, String) {
        let (status, text) = self.read_state();
        let status = match status {
            TabStatus::Starting => TabStatusState::Connecting,
            _ => TabStatusState::Read,
        };
        (status, text.to_owned())
    }

    #[cfg(any(test, feature = "automation"))]
    pub fn show_same(&self) -> bool {
        self.show_same
    }

    #[cfg(any(test, feature = "automation"))]
    pub fn include_volatile(&self) -> bool {
        self.options.include_volatile
    }

    #[cfg(any(test, feature = "automation"))]
    pub fn include_status(&self) -> bool {
        self.options.include_status
    }

    /// The cluster list changed: follows renames, stops a read still running on a cluster that
    /// was paused or removed, and drops whatever a re-pointed cluster's column holds.
    fn clusters_changed(&mut self, cx: &mut Context<Self>) {
        self.follow_names(cx);
        let held: Vec<Option<&'static str>> = {
            let known = &self.source.read(cx).clusters;
            self.clusters
                .iter()
                .zip(&self.pins)
                .map(|(cluster, pin)| column_held(cluster, pin.as_ref(), known))
                .collect()
        };
        let mut stopped = false;
        for (side, why) in held.into_iter().enumerate() {
            let Some(why) = why else { continue };
            let stop = match &self.reads[side] {
                SideRead::Reading => true,
                SideRead::Unavailable(said) => why == CHANGED && said != CHANGED,
                _ => why == CHANGED,
            };
            if stop {
                self.fetches[side] = Task::ready(());
                self.reads[side] = SideRead::Unavailable(why.to_owned());
                self.read_at[side] = None;
                self.withdraw(side, why);
                stopped = true;
            }
        }
        if stopped {
            self.recompare(cx);
        }
        let marks = self.marks(cx);
        // Also when a cluster connected or disconnected, which changes what is left out.
        let left_out = self.model.left_out != self.left_out_text(cx);
        let notes = self.notes != self.column_notes(cx);
        if stopped || left_out || notes || self.marked != marks {
            self.marked = marks;
            self.rebuild_model(cx);
        }
    }

    /// Why each column's answer is from before now: its cluster was paused, removed or
    /// disconnected since.
    fn marks(&self, cx: &App) -> Vec<Option<&'static str>> {
        let known = &self.source.read(cx).clusters;
        self.clusters
            .iter()
            .enumerate()
            .map(|(side, cluster)| {
                let held = column_held(cluster, self.pins[side].as_ref(), known);
                held.or_else(|| {
                    let read = self.read_at.get(side).copied().flatten()?;
                    let now = known.iter().find(|c| c.info.name == *cluster)?;
                    (read.connected && !is_connected(now)).then_some(DISCONNECTED)
                })
            })
            .collect()
    }

    /// Compares off the UI thread: objects can be large. A newer run replaces this one. During a
    /// refresh the last answers are compared until every new one is in.
    fn recompare(&mut self, cx: &mut Context<Self>) {
        let answered = !self.reads.iter().any(|r| matches!(r, SideRead::Reading));
        let reads = match &self.kept {
            Some(kept) if !answered => kept.clone(),
            _ => self.reads.clone(),
        };
        let (target, options) = (self.target.clone(), self.options);
        self.rebuild = Some(cx.spawn(async move |this, cx| {
            let comparison = cx
                .background_spawn(async move { compare(&target, &reads, options) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.comparison = Arc::new(comparison);
                if answered {
                    view.kept = None;
                }
                view.rebuild_model(cx);
            });
        }));
    }

    fn rebuild_model(&mut self, cx: &mut Context<Self>) {
        self.model = CompareModel::new(
            &self.target,
            &self.clusters,
            &self.names,
            &self.comparison,
            self.show_same,
        );
        self.model.mark_old(&self.marked, &self.comparison);
        if self.kept.is_some() {
            self.model.mark_reading_again(&self.marked);
        }
        self.notes = self.column_notes(cx);
        for (header, note) in self.model.headers.iter_mut().zip(&self.notes) {
            header.note = note.clone();
            // Where the context points now says what changed.
            if header.note.reopen.is_some() && header.note.server.is_some() {
                header.status = UNAVAILABLE.to_owned();
            }
        }
        self.model.read = self.age_line(cx);
        self.model.left_out = self.left_out_text(cx);
        self.rebuild_detail(cx);
    }

    /// The age of the oldest answer shown, unless a cluster is still being read. It also says
    /// how many columns are from before their cluster was paused or removed.
    fn age_line(&self, cx: &App) -> Option<String> {
        if self.is_reading() || self.comparison.sides.contains(&SideState::Reading) {
            return None;
        }
        let now = cx.background_executor().now();
        let oldest = self.read_at.iter().flatten().map(|at| at.age(now)).max()?;
        let old = self
            .marked
            .iter()
            .zip(&self.read_at)
            .filter(|(why, at)| why.is_some() && at.is_some())
            .count();
        Some(read_text(oldest, old))
    }

    fn tick_age(&mut self, cx: &mut Context<Self>) {
        let read = self.age_line(cx);
        if self.model.read != read {
            self.model.read = read;
            cx.notify();
        }
    }

    fn left_out_text(&self, cx: &App) -> Option<String> {
        text::left_out_text(self.left_out(cx))
    }

    /// How many connected clusters are not among the columns. A problem's pair is two on
    /// purpose.
    fn left_out(&self, cx: &App) -> usize {
        if self.problem_pair {
            return 0;
        }
        self.source
            .read(cx)
            .clusters
            .iter()
            .filter(|c| !c.paused && is_connected(c))
            .filter(|c| !self.clusters.contains(&c.info.name))
            .filter(|c| {
                self.members
                    .as_ref()
                    .is_none_or(|members| members.contains(&c.info.name))
            })
            .count()
    }

    /// What the body says while no row is listed.
    fn render_empty(&self, empty: &EmptyBody, muted: Hsla) -> impl IntoElement + use<> {
        v_flex()
            .id("compare-empty")
            .aria_label(empty.text.clone())
            .size_full()
            .items_start()
            .gap_2()
            .p_3()
            .text_xs()
            .text_color(muted)
            .child(div().w_full().whitespace_normal().child(empty.text.clone()))
            .children(empty.show.filter(|_| !self.show_same).map(|label| {
                Button::new("compare-empty-show")
                    .xsmall()
                    .label(label)
                    .on_click(registry::on_click(ToggleCompareSame))
            }))
            .test_support()
    }

    fn render_rows(
        &mut self,
        range: std::ops::Range<usize>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let theme = cx.theme().clone();
        let view = cx.weak_entity();
        range
            .filter_map(|ix| {
                let row = self.model.rows.get(ix)?;
                let differs = row.state == RowState::Differs;
                let color = match row.state {
                    RowState::Differs | RowState::Same => theme.foreground,
                    RowState::Hidden | RowState::NotCompared => theme.muted_foreground,
                };
                let selected = self.cursor.as_ref() == Some(&row.path);
                let path = row.path.clone();
                let cells = row.cells.iter().zip(&row.marks).enumerate();
                let cells = cells.map(|(side, (cell, mark))| {
                    let (view, path) = (view.clone(), path.clone());
                    let color = match mark {
                        CellMark { outlier: true, .. } => theme.warning,
                        CellMark { absent: true, .. } => theme.muted_foreground,
                        _ => color,
                    };
                    let text = match mark.outlier {
                        true => format!("{DIFFERS} {cell}"),
                        false => cell.clone(),
                    };
                    div()
                        .id(("compare-cell", side))
                        .flex_1()
                        .min_w(at_base(CELL_WIDTH))
                        .truncate()
                        .text_color(color)
                        .when(mark.absent, |el| el.italic())
                        .tooltip(move |window, cx| {
                            detail::cell_tooltip(view.clone(), path.clone(), side, window, cx)
                        })
                        .child(text)
                        .test_support()
                });
                Some(
                    h_flex()
                        .id(("compare-row", ix))
                        .role(gpui_kit::accesskit::Role::Button)
                        .aria_label(row.label.clone())
                        .h(at_base(ROW_HEIGHT))
                        .w_full()
                        .px_3()
                        .gap_3()
                        .text_xs()
                        .cursor_pointer()
                        .border_1()
                        .border_color(super::theme::cursor_ring(&theme, selected))
                        .when(selected, |el| el.bg(theme.list_active))
                        .when(!selected, |el| el.hover(|el| el.bg(theme.list_hover)))
                        .on_click(registry::on_click(SelectCompareRow { path: path.clone() }))
                        .child(
                            h_flex()
                                .w(at_base(PATH_WIDTH))
                                .flex_none()
                                .child(
                                    div()
                                        .w(at_base(MARK_WIDTH))
                                        .flex_none()
                                        .text_color(theme.warning)
                                        .when(differs, |el| el.child(DIFFERS)),
                                )
                                .child(
                                    div()
                                        .id("compare-field")
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_color(if differs { theme.warning } else { color })
                                        .tooltip({
                                            let path = path.clone();
                                            move |window, cx| {
                                                detail::tooltip(path.clone(), window, cx)
                                            }
                                        })
                                        .child(path.clone()),
                                ),
                        )
                        .child(self.columns(("compare-row-cells", ix), cells))
                        .test_support()
                        .into_any_element(),
                )
            })
            .collect()
    }

    /// The cluster columns of a line, beside its field: each at least [`CELL_WIDTH`], scrolled
    /// sideways together when they don't fit.
    fn columns<E: IntoElement>(
        &self,
        id: impl Into<ElementId>,
        cells: impl ExactSizeIterator<Item = E>,
    ) -> impl IntoElement {
        let count = cells.len() as f32;
        let width = count * CELL_WIDTH + (count - 1.).max(0.) * CELL_GAP;
        div()
            .id(id)
            .flex_1()
            .min_w_0()
            .overflow_x_scroll()
            // A vertical wheel over a row still scrolls the rows.
            .restrict_scroll_to_axis()
            .track_scroll(&self.hscroll)
            .child(
                h_flex()
                    .w_full()
                    .min_w(at_base(width))
                    .items_start()
                    .gap_3()
                    .children(cells),
            )
    }
}

impl Focusable for CompareView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl DockItem for CompareView {
    fn tab_key(&self) -> TabKey {
        TabKey::Compare(self.origin.clone(), self.target.clone())
    }

    fn tab_title(&self) -> SharedString {
        format!("Compare {}", single_line(&self.target.name)).into()
    }

    fn tab_tooltip(&self) -> SharedString {
        format!(
            "Compare {} across clusters. Read-only.",
            title(&self.target)
        )
        .into()
    }

    fn tab_status(&self) -> TabStatus {
        self.read_state().0
    }

    fn tab_status_text(&self) -> String {
        self.read_state().1.to_owned()
    }

    fn tab_focus(&self) -> FocusHandle {
        self.focus.clone()
    }

    fn can_restart(&self) -> bool {
        false
    }
}

impl Render for CompareView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let detail = self.render_detail(cx);
        let theme = cx.theme();
        let rows = self.model.rows.len();
        let headers = self.model.headers.iter().enumerate().map(|(ix, side)| {
            let color = if side.problem {
                theme.danger
            } else {
                theme.muted_foreground
            };
            let status = side.full.clone();
            v_flex()
                .id(("compare-side", ix))
                .aria_label(side.label())
                .flex_1()
                .min_w(at_base(CELL_WIDTH))
                .child(side_name(&side.name))
                .child(
                    div()
                        .id("compare-side-status")
                        .whitespace_normal()
                        .line_clamp(3)
                        .text_color(color)
                        .tooltip(move |window, cx| detail::tooltip(status.clone(), window, cx))
                        .child(side.status.clone()),
                )
                .children(self.render_note("compare-reopen", ix, cx))
                .test_support()
        });
        let note = |id: &'static str, text: String, color: Hsla| {
            div()
                .id(id)
                .aria_label(text.clone())
                // A long one wraps in a narrow dock instead of running out of it.
                .min_w_0()
                .max_w_full()
                .whitespace_normal()
                .text_xs()
                .text_color(color)
                .child(text)
                .test_support()
        };
        let muted = theme.muted_foreground;
        let element = v_flex()
            .id("compare")
            .key_context(COMPARE_VIEW)
            .track_focus(&self.focus)
            .size_full()
            .min_w_0()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(
                v_flex()
                    .p_3()
                    .gap_1()
                    .child(
                        div()
                            .id("compare-title")
                            .aria_label(self.model.title.clone())
                            .truncate()
                            .child(self.model.title.clone())
                            .test_support(),
                    )
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap_x_3()
                            .child(note("compare-verdict", self.model.verdict.clone(), muted))
                            .children(
                                self.model
                                    .read
                                    .clone()
                                    .map(|read| note("compare-read", read, muted)),
                            ),
                    )
                    .children(
                        self.model
                            .left_out
                            .clone()
                            .map(|text| note("compare-left-out", text, theme.warning)),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .child(
                                Button::new("compare-refresh")
                                    .xsmall()
                                    .ghost()
                                    .label("Refresh")
                                    .tooltip_with_action(
                                        "Read the object again on every cluster",
                                        &RefreshCompare,
                                        Some(COMPARE_VIEW),
                                    )
                                    .on_click(registry::on_click(RefreshCompare)),
                            )
                            .child(
                                Button::new("compare-show-same")
                                    .xsmall()
                                    .ghost()
                                    .label("Show Matching")
                                    .selected(self.show_same)
                                    .tooltip("Show the fields that match or were not compared too")
                                    .on_click(registry::on_click(ToggleCompareSame)),
                            )
                            .child(
                                Button::new("compare-include-volatile")
                                    .xsmall()
                                    .ghost()
                                    .label("Cluster-Assigned")
                                    .selected(self.options.include_volatile)
                                    .tooltip(
                                        "Include the metadata each cluster assigns for itself, \
                                         such as uid and managedFields",
                                    )
                                    .on_click(registry::on_click(ToggleCompareVolatile)),
                            )
                            .child(
                                Button::new("compare-include-status")
                                    .xsmall()
                                    .ghost()
                                    .label("Status")
                                    .selected(self.options.include_status)
                                    .tooltip("Compare what each cluster reports in status too")
                                    .on_click(registry::on_click(ToggleCompareStatus)),
                            )
                            .child(
                                Button::new("compare-copy")
                                    .xsmall()
                                    .ghost()
                                    .label("Copy Comparison")
                                    .disabled(!self.can_copy())
                                    .tooltip(
                                        "Copy the differing fields as Markdown, with their \
                                         values. A Secret's values stay hidden.",
                                    )
                                    .on_click(registry::on_click(CopyComparison)),
                            ),
                    ),
            );
        // A field opened in full takes the table's place: a dock is too short for both.
        let element = match detail {
            Some(detail) => element.child(detail),
            None => element
                .child(
                    h_flex()
                        .items_start()
                        .px_3()
                        .pb_2()
                        .gap_3()
                        .text_xs()
                        .border_b_1()
                        .border_color(theme.border)
                        // The rows' own border, so headers and cells line up.
                        .border_x_1()
                        .child(
                            div()
                                .id("compare-field-header")
                                .w(at_base(PATH_WIDTH))
                                .flex_none()
                                .child("Field")
                                .test_support(),
                        )
                        .child(self.columns("compare-headers", headers)),
                )
                .child(div().flex_1().min_h_0().map(|el| {
                    match &self.model.empty {
                        Some(empty) => el.child(self.render_empty(empty, muted)),
                        None => el.child(
                            uniform_list("compare-rows", rows, cx.processor(Self::render_rows))
                                .track_scroll(&self.scroll)
                                .size_full(),
                        ),
                    }
                }))
                // The sideways scrollbar has its own room, so it covers no row.
                .child(
                    div()
                        .id("compare-scrollbar")
                        .relative()
                        .flex_none()
                        .w_full()
                        .h(px(SCROLLBAR_HEIGHT))
                        .child(
                            div()
                                .absolute()
                                .top_0()
                                .bottom_0()
                                // Under the cluster columns alone: past the field and its spacing.
                                .left(at_base(PATH_WIDTH + 2. * CELL_GAP))
                                .right(at_base(CELL_GAP))
                                .child(
                                    Scrollbar::horizontal(&self.hscroll)
                                        .id("compare-hscrollbar")
                                        .mode(ScrollbarMode::Always)
                                        .viewport_from_layout(),
                                ),
                        )
                        .test_support(),
                ),
        };
        Self::bind_actions(registry::OnView::new(element, cx)).into_element()
    }
}

#[cfg(test)]
#[path = "compare_tests.rs"]
mod tests;
