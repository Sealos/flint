//! A snapshot per set dashboard. Opening it reads each member's release list (metadata only).
//! Helm's Details reads, which fetch records, wait for an explicit Compare versions and then
//! cover the displayed page only (ADR-0025). That consent lasts until a refresh or a member
//! change and is never saved. Dropping the task cancels outstanding reads on close or feed change.
//! What is not known (a member not read, a list cut short, a record not read) is never counted
//! as the same as anything, nor as not installed. The table is drawn in [`table`].

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::hash::{DefaultHasher, Hash as _, Hasher as _};

use flint_core::CoreHandle;
use flint_core::helm::{HelmError, HelmOutput, HelmPin, HelmQuery, LimitedView, MASK, ReleaseRef};
use futures::{StreamExt as _, stream};
use gpui_kit::*;
use jiff::Timestamp;
use serde::Deserialize;

use super::super::feed::FeedId;
use super::SetDashboardView;

#[path = "set_helm_table.rs"]
mod table;

/// Open the Helm releases tab of one member on the release a cell of the set's matrix shows.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = cluster_sets, no_json)]
#[serde(deny_unknown_fields)]
pub struct OpenSetHelmRelease {
    pub cluster: String,
    pub namespace: String,
    pub name: String,
    /// The [`SetDashboardView::drawn_feeds`] the cell was drawn with.
    #[serde(default)]
    pub drawn: Option<u64>,
}

const NOT_INSTALLED: &str = "Not installed";
const PAGE: usize = 12;
/// What is compared of a release: its status, chart version and app version.
const FIELDS: usize = 3;
const CHART: usize = 1;
const APP: usize = 2;
const PARALLEL: usize = 4;
/// The most characters kept of a status or version: a record can decode to 32 MiB.
const CAP: usize = 64;
type Key = (String, String); // name, namespace

#[derive(Default)]
pub(in crate::ui) struct Matrix {
    pub(in crate::ui) core: Option<CoreHandle>,
    /// Per member, a core bound to the definition the set admitted: a Helm read for a member
    /// that has changed is refused. A member without one is never read.
    pub(in crate::ui) bound: BTreeMap<String, CoreHandle>,
    members: Vec<(String, Option<FeedId>)>,
    lists: BTreeMap<String, List>,
    /// Why a member that was asked has no list.
    errors: BTreeMap<String, HelmError>,
    pins: BTreeMap<String, HelmPin>,
    /// The server each member was read on.
    servers: BTreeMap<String, String>,
    /// Every release of any list, those the lists show to differ first, then by name.
    keys: Vec<Key>,
    start: usize,
    loading: bool,
    /// Set by Compare versions: only then are records read, for the visible page. Kept for
    /// this matrix only, so a refresh or a member change asks again.
    compare: bool,
    /// Show only the releases known to differ.
    differences_only: bool,
    /// The records asked for and not answered yet: those in [`Self::queue`] and those being
    /// read, [`PARALLEL`] at once.
    reading: BTreeSet<(String, Key)>,
    queue: VecDeque<(String, Key)>,
    in_flight: usize,
    /// The first release of the page while only the differences show; [`Self::start`] keeps the
    /// place in the whole list.
    differences_start: usize,
    /// When the earliest list on screen was read.
    read_at: Option<Timestamp>,
    /// When the first record on screen was read.
    versions_read_at: Option<Timestamp>,
    /// Shared by every row's member columns, so they scroll together and the release stays put.
    scroll: ScrollHandle,
    /// The cell with focus that was last scrolled into view.
    revealed: Option<SharedString>,
    /// The list reads, then the record reads under way.
    tasks: Vec<Task<()>>,
}

struct List {
    partial: Option<Partial>,
    releases: BTreeMap<Key, Release>,
}

struct Release {
    status: Text,
    /// Chart version and app version, once the record is read.
    versions: Option<Result<(Text, Text), HelmError>>,
}

/// A status or version as it is drawn, cut to [`CAP`] characters, and what stands for the whole
/// of it when two are compared: a record can hold megabytes, which are not kept.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Text {
    shown: String,
    whole: u64,
    /// Hidden values were scrubbed out of it, so it can't be compared.
    hidden: bool,
}

impl Text {
    /// Stands for the value when it is compared as a status or chart version, which every
    /// release has: empty is unknown, and so is one with hidden values scrubbed out.
    fn status(&self) -> Option<u64> {
        (!self.hidden && !self.shown.is_empty()).then_some(self.whole)
    }

    fn chart(&self) -> Option<u64> {
        self.status()
    }

    /// An app version is optional, so none is a value of its own.
    fn app(&self) -> Option<u64> {
        (!self.hidden).then_some(self.whole)
    }

    fn new(text: &str) -> Self {
        let mut hasher = DefaultHasher::new();
        text.hash(&mut hasher);
        Self {
            shown: short(text),
            whole: hasher.finish(),
            hidden: text.contains(MASK),
        }
    }
}

/// Why a list is only a part: a few words, and everything Flint knows of it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Partial {
    short: &'static str,
    full: String,
}

impl Partial {
    fn of(truncated: bool, timed_out: bool, limited: &[LimitedView]) -> Option<Self> {
        let short = if timed_out || limited.iter().any(|l| l.unanswered > 0) {
            "Partial list: timed out"
        } else if !limited.is_empty() {
            "Partial list: not all allowed"
        } else if truncated {
            "Partial list: cut short"
        } else {
            return None;
        };
        let mut notes: Vec<String> = limited.iter().map(LimitedView::note).collect();
        if timed_out {
            notes.insert(
                0,
                "The list did not finish in time, so releases may be missing.".to_owned(),
            );
        } else if truncated {
            notes.insert(0, "Flint read only part of this list.".to_owned());
        }
        Some(Self {
            short,
            full: notes.join(" "),
        })
    }
}

/// A few words for why a member's releases could not be listed.
fn error_reason(error: &HelmError) -> &'static str {
    match error {
        HelmError::Forbidden | HelmError::ConfigMapsForbidden => "Not allowed to list releases",
        HelmError::Unauthorized => "Sign-in not accepted",
        HelmError::TimedOut => "Timed out",
        HelmError::Unreachable => "Not reachable",
        HelmError::Changed => "Kubeconfig changed",
        HelmError::Unsettled => "Kubeconfig unconfirmed",
        HelmError::NotConnected => "Not connected",
        HelmError::Failed(_) => "Cluster error",
        _ => "Not read",
    }
}

/// What is known of one release across the set.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Verdict {
    /// Two members are known to differ: in status, in versions, or one has it and one does not.
    differs: bool,
    /// Every member is known to have it or not, two of them or more, and the versions of each
    /// that has it were read.
    compared: bool,
}

/// The members to read: showing a feed and bound to the definition the set admitted. A member
/// without a bound core is never read, so a changed context cannot reach the matrix.
fn readable<V>(members: &[(String, Option<FeedId>)], bound: &BTreeMap<String, V>) -> Vec<String> {
    members
        .iter()
        .filter(|(cluster, feed)| feed.is_some() && bound.contains_key(cluster))
        .map(|(cluster, _)| cluster.clone())
        .collect()
}

/// `text` from a cluster, on one line and at most [`CAP`] characters, with an ellipsis when cut.
fn short(text: &str) -> String {
    let mut chars = text.chars();
    let mut out: String = chars
        .by_ref()
        .take(CAP)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

async fn list(core: CoreHandle, cluster: &str) -> Result<(HelmPin, List), HelmError> {
    let pin = core.helm_pin(cluster).await?;
    let HelmOutput::Releases {
        releases,
        truncated,
        timed_out,
        limited,
        ..
    } = core.helm_read(cluster, &pin, HelmQuery::List).await?
    else {
        return Err(HelmError::BadOutput);
    };
    let list = List {
        partial: Partial::of(truncated, timed_out, &limited),
        releases: releases
            .iter()
            .map(|r| {
                (
                    (r.name.clone(), r.namespace.clone()),
                    Release {
                        status: Text::new(&r.status),
                        versions: None,
                    },
                )
            })
            .collect(),
    };
    Ok((pin, list))
}

impl SetDashboardView {
    pub(in crate::ui) fn sync_helm(&mut self, cx: &mut Context<Self>) {
        let Some(core) = self.helm.core.clone() else {
            return;
        };
        let bound = self.helm.bound.clone();
        // Card severity can change the order on every update. Keep columns stable.
        let mut members: Vec<_> = self
            .model
            .cards
            .iter()
            .map(|c| {
                (
                    c.cluster.clone(),
                    c.feed.clone().filter(|_| c.state.counts()),
                )
            })
            .collect();
        members.sort_by(|a, b| a.0.cmp(&b.0));
        if members == self.helm.members {
            return;
        }
        let clusters = readable(&members, &bound);
        let servers = self
            .model
            .cards
            .iter()
            .filter(|c| clusters.contains(&c.cluster))
            .map(|c| (c.cluster.clone(), c.server.clone()))
            .collect();
        self.helm = Matrix {
            core: Some(core),
            bound: bound.clone(),
            loading: true,
            members,
            servers,
            differences_only: self.helm.differences_only,
            ..Default::default()
        };
        let task = cx.spawn(async move |this, cx| {
            let lists = stream::iter(clusters.into_iter().filter_map(|cluster| {
                let core = bound.get(&cluster)?.clone();
                Some(async move {
                    let result = list(core, &cluster).await;
                    (cluster, result, Timestamp::now())
                })
            }))
            .buffer_unordered(PARALLEL)
            .collect::<Vec<_>>()
            .await;
            let _ = this.update(cx, |view, cx| {
                let matrix = &mut view.helm;
                for (cluster, result, at) in lists {
                    matrix.answered(cluster, result, at);
                }
                matrix.loaded();
                // Lists only: no record is read until Compare versions.
                view.helm_page(0, cx);
            });
        });
        self.helm.tasks = vec![task];
        cx.notify();
    }

    pub(in crate::ui) fn refresh_helm(&mut self, cx: &mut Context<Self>) {
        self.helm.members.clear();
        self.sync_helm(cx);
    }

    /// Compare versions: read the records of the visible page, and of each page turned to
    /// after it, until a refresh or a member change.
    pub(in crate::ui) fn compare_helm_versions(&mut self, cx: &mut Context<Self>) {
        if self.helm.can_compare() {
            let wanted = self.helm.compare_reads();
            self.read_helm_records(wanted, cx);
            cx.notify();
        }
    }

    pub(in crate::ui) fn previous_helm_page(&mut self, cx: &mut Context<Self>) {
        if self.helm.has_previous() {
            self.helm_page(self.helm.current_start().saturating_sub(PAGE), cx);
        }
    }

    pub(in crate::ui) fn next_helm_page(&mut self, cx: &mut Context<Self>) {
        if self.helm.has_next() {
            self.helm_page(self.helm.current_start() + PAGE, cx);
        }
    }

    /// Shows only the releases known to differ, or all again, where it was. Reads under way go
    /// on: one of a row now hidden may be what shows that it differs.
    pub(in crate::ui) fn toggle_helm_differences(&mut self, cx: &mut Context<Self>) {
        if self.helm.can_filter() {
            let wanted = self.helm.toggle_differences();
            self.read_helm_records(wanted, cx);
            cx.notify();
        }
    }

    /// Scrolls the member columns by one, the release column staying where it is.
    pub(in crate::ui) fn scroll_helm(&mut self, right: bool, cx: &mut Context<Self>) {
        self.helm.scroll_by_column(right);
        cx.notify();
    }

    /// Turns to the page at `start`, ending the reads of the page left.
    fn helm_page(&mut self, start: usize, cx: &mut Context<Self>) {
        let matrix = &mut self.helm;
        if matrix.core.is_none() || !matrix.can_turn_to(start) {
            return;
        }
        matrix.tasks.clear();
        matrix.reading.clear();
        matrix.queue.clear();
        matrix.in_flight = 0;
        let wanted = matrix.turn_to(start).unwrap_or_default();
        cx.notify();
        self.read_helm_records(wanted, cx);
    }

    fn read_helm_records(&mut self, wanted: Vec<(String, Key)>, cx: &mut Context<Self>) {
        self.helm.enqueue(wanted);
        self.read_next_records(cx);
    }

    /// Starts queued reads until [`PARALLEL`] are under way.
    fn read_next_records(&mut self, cx: &mut Context<Self>) {
        let matrix = &mut self.helm;
        while matrix.in_flight < PARALLEL {
            let Some((cluster, key)) = matrix.queue.pop_front() else {
                return;
            };
            // Only a member that was listed is ever queued, and it has both.
            let (Some(core), Some(pin)) = (
                matrix.bound.get(&cluster).cloned(),
                matrix.pins.get(&cluster).cloned(),
            ) else {
                matrix.reading.remove(&(cluster, key));
                continue;
            };
            matrix.in_flight += 1;
            let task = cx.spawn(async move |this, cx| {
                let result = match ReleaseRef::new(&key.0, &key.1) {
                    Ok(release) => {
                        core.helm_read(&cluster, &pin, HelmQuery::Details(release))
                            .await
                    }
                    Err(err) => Err(err),
                };
                let _ = this.update(cx, |view, cx| view.record_read(cluster, key, result, cx));
            });
            matrix.tasks.push(task);
        }
    }

    fn record_read(
        &mut self,
        cluster: String,
        key: Key,
        result: Result<HelmOutput, HelmError>,
        cx: &mut Context<Self>,
    ) {
        let matrix = &mut self.helm;
        matrix.in_flight = matrix.in_flight.saturating_sub(1);
        matrix.reading.remove(&(cluster.clone(), key.clone()));
        if let Some(release) = matrix
            .lists
            .get_mut(&cluster)
            .and_then(|list| list.releases.get_mut(&key))
        {
            release.versions = Some(match result {
                Ok(HelmOutput::Details(d)) => {
                    if !d.status.is_empty() {
                        release.status = Text::new(&d.status);
                    }
                    // Every chart has a version: without one, the record was not readable.
                    if d.chart_version.is_empty() {
                        Err(HelmError::BadOutput)
                    } else {
                        matrix.versions_read_at.get_or_insert_with(Timestamp::now);
                        Ok((Text::new(&d.chart_version), Text::new(&d.app_version)))
                    }
                }
                Ok(_) => Err(HelmError::BadOutput),
                Err(error) => Err(error),
            });
        }
        // An answer can take a release out of the differences, and another onto the page.
        if matrix.compare {
            let shown = matrix.records_of(matrix.page());
            matrix.enqueue(shown);
        }
        cx.notify();
        self.read_next_records(cx);
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(in crate::ui) struct Row {
    name: String,
    namespace: String,
    cells: Vec<Cell>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
struct Cell {
    cluster: String,
    chart: String,
    app: String,
    /// Empty when the member does not hold the release, or is not known to.
    status: String,
    note: Option<&'static str>,
    /// Why its versions could not be read.
    why: Option<String>,
    /// What stands for the whole status, chart version and app version, each only when its
    /// record was read and it is known: what is drawn is cut.
    #[serde(skip)]
    whole: [Option<u64>; FIELDS],
    /// "Drift" from the most common combination, "Different" when none is most common, or
    /// "Missing" where another member has the release.
    mark: Option<&'static str>,
    /// The member's list holds the release, so the cell opens it.
    held: bool,
}

impl Cell {
    /// `reading`: whether the release's record is being read now.
    fn new(cluster: &str, release: Option<&Release>, missing: &'static str, reading: bool) -> Self {
        let mut cell = Self {
            cluster: cluster.to_owned(),
            chart: String::new(),
            app: String::new(),
            status: String::new(),
            note: Some(missing),
            why: None,
            whole: Default::default(),
            mark: None,
            held: false,
        };
        if let Some(r) = release {
            cell.held = true;
            cell.status.clone_from(&r.status.shown);
            cell.note = match &r.versions {
                Some(Ok((chart, app))) => {
                    cell.whole = [r.status.status(), chart.chart(), app.app()];
                    if cell.whole[CHART].is_some() {
                        cell.chart.clone_from(&chart.shown);
                    }
                    if cell.whole[APP].is_some() {
                        cell.app.clone_from(&app.shown);
                    }
                    // Hidden values were scrubbed out of it: not comparable, so it never votes.
                    [chart, app, &r.status]
                        .iter()
                        .any(|v| v.hidden)
                        .then_some("Version hidden")
                }
                Some(Err(error)) => {
                    cell.why = Some(error.to_string());
                    Some("Versions unavailable")
                }
                None if reading => Some("Loading versions…"),
                None => Some("Versions not read"),
            };
        }
        cell
    }
}

impl Row {
    fn new((name, namespace): &Key, mut cells: Vec<Cell>) -> Self {
        // Field by field, among the values known: one hidden or missing takes no other with it.
        for field in 0..FIELDS {
            let mut counts = BTreeMap::new();
            for value in cells.iter().filter_map(|c| c.whole[field]) {
                *counts.entry(value).or_insert(0usize) += 1;
            }
            if counts.len() < 2 {
                continue;
            }
            let most = counts.values().copied().max().unwrap_or_default();
            let mut leading = counts.iter().filter(|(_, n)| **n == most);
            let first = leading.next().map(|(value, _)| *value);
            // With two values in the lead, none is the odd one out.
            let reference = first.filter(|_| leading.next().is_none());
            for cell in &mut cells {
                let Some(value) = cell.whole[field] else {
                    continue;
                };
                match reference {
                    None => cell.mark = Some("Different"),
                    Some(reference) if value != reference => {
                        cell.mark.get_or_insert("Drift");
                    }
                    Some(_) => {}
                }
            }
        }
        if cells.iter().any(|c| c.held) {
            for cell in cells.iter_mut().filter(|c| c.note == Some(NOT_INSTALLED)) {
                cell.mark = Some("Missing");
            }
        }
        Self {
            name: name.clone(),
            namespace: namespace.clone(),
            cells,
        }
    }
}

impl Matrix {
    /// Takes a member's answer to the list read, at `at`.
    fn answered(
        &mut self,
        cluster: String,
        result: Result<(HelmPin, List), HelmError>,
        at: Timestamp,
    ) {
        match result {
            Ok((pin, list)) => {
                self.listed_at(at);
                self.pins.insert(cluster.clone(), pin);
                self.insert(cluster, list);
            }
            Err(error) => {
                self.errors.insert(cluster, error);
            }
        }
    }

    /// The members answer in their own time: the oldest list is the one to name.
    fn listed_at(&mut self, at: Timestamp) {
        self.read_at = Some(self.read_at.map_or(at, |before| before.min(at)));
    }

    fn insert(&mut self, cluster: String, list: List) {
        self.keys.extend(list.releases.keys().cloned());
        self.lists.insert(cluster, list);
    }

    /// The order is fixed here, from the lists alone: a record read later never moves a row.
    fn loaded(&mut self) {
        self.loading = false;
        let mut keys = std::mem::take(&mut self.keys);
        keys.sort();
        keys.dedup();
        keys.sort_by_cached_key(|key| !self.verdict(key).differs);
        self.keys = keys;
    }

    fn verdict(&self, key: &Key) -> Verdict {
        let mut holders = 0;
        let mut absent = 0;
        let mut read = 0;
        let mut values: [BTreeSet<u64>; FIELDS] = Default::default();
        for list in self.lists.values() {
            let Some(release) = list.releases.get(key) else {
                // Only a whole list can say that a release is not there.
                absent += usize::from(list.partial.is_none());
                continue;
            };
            holders += 1;
            // A part of a list may not show the newest revision: its status counts only once
            // the record was read.
            let newest = list.partial.is_none() || matches!(release.versions, Some(Ok(_)));
            let status = newest.then(|| release.status.status()).flatten();
            let (chart, app) = match &release.versions {
                Some(Ok((chart, app))) => (chart.chart(), app.app()),
                _ => (None, None),
            };
            read += usize::from(status.is_some() && chart.is_some() && app.is_some());
            for (values, value) in values.iter_mut().zip([status, chart, app]) {
                values.extend(value);
            }
        }
        let all_known = holders + absent == self.members.len();
        Verdict {
            differs: values.iter().any(|v| v.len() > 1) || holders > 0 && absent > 0,
            compared: holders > 0 && read == holders && all_known && self.members.len() >= 2,
        }
    }

    /// The releases the table pages through.
    fn shown(&self) -> Vec<&Key> {
        self.keys
            .iter()
            .filter(|key| !self.differences_only || self.verdict(key).differs)
            .collect()
    }

    fn current_start(&self) -> usize {
        if self.differences_only {
            self.differences_start
        } else {
            self.start
        }
    }

    /// The first release of the page, also after a record read took one out of the differences.
    fn page_start(&self, shown: usize) -> usize {
        let start = self.current_start();
        if start < shown {
            start
        } else {
            shown.saturating_sub(1) / PAGE * PAGE
        }
    }

    fn can_turn_to(&self, start: usize) -> bool {
        !self.loading && (start == 0 || start < self.shown().len())
    }

    /// Show the page at `start`. Returns the records to read for it, by member and release:
    /// none before Compare versions. `None` when that page cannot be shown.
    fn turn_to(&mut self, start: usize) -> Option<Vec<(String, Key)>> {
        if !self.can_turn_to(start) {
            return None;
        }
        if self.differences_only {
            self.differences_start = start;
        } else {
            self.start = start;
        }
        if !self.compare {
            return Some(Vec::new());
        }
        Some(self.records_of(self.page()))
    }

    /// Compare versions, and what to read for it: the page shown and, while only the
    /// differences show, the page of the whole list too, where a difference in versions alone
    /// is found.
    fn compare_reads(&mut self) -> Vec<(String, Key)> {
        self.compare = true;
        let mut keys = self.page();
        if self.differences_only {
            for key in self.keys.iter().skip(self.start).take(PAGE) {
                if !keys.contains(&key) {
                    keys.push(key);
                }
            }
        }
        self.records_of(keys)
    }

    /// Switches between the whole list and its differences, and what is now to be read.
    fn toggle_differences(&mut self) -> Vec<(String, Key)> {
        self.differences_only = !self.differences_only;
        self.differences_start = 0;
        self.turn_to(self.current_start()).unwrap_or_default()
    }

    fn enqueue(&mut self, wanted: Vec<(String, Key)>) {
        self.reading.extend(wanted.iter().cloned());
        self.queue.extend(wanted);
    }

    /// The records of `keys` not read yet and not asked for.
    fn records_of(&self, keys: Vec<&Key>) -> Vec<(String, Key)> {
        let mut reads = Vec::new();
        for key in keys {
            for (cluster, list) in &self.lists {
                if list.releases.get(key).is_some_and(|r| r.versions.is_none())
                    && !self.reading.contains(&(cluster.clone(), key.clone()))
                {
                    reads.push((cluster.clone(), key.clone()));
                }
            }
        }
        reads
    }

    /// Refresh needs the bound cores of a validated dashboard read.
    pub(in crate::ui) fn can_refresh(&self) -> bool {
        self.core.is_some() && !self.bound.is_empty()
    }

    pub(in crate::ui) fn can_compare(&self) -> bool {
        self.can_refresh() && !self.loading && !self.compare && !self.keys.is_empty()
    }

    pub(in crate::ui) fn can_filter(&self) -> bool {
        !self.loading && !self.keys.is_empty()
    }

    pub(in crate::ui) fn has_previous(&self) -> bool {
        self.current_start() > 0
    }

    pub(in crate::ui) fn has_next(&self) -> bool {
        self.current_start() + PAGE < self.shown().len()
    }

    /// The definition `cluster`'s releases were read on.
    pub(in crate::ui) fn pin_of(&self, cluster: &str) -> Option<HelmPin> {
        self.pins.get(cluster).cloned()
    }

    /// The server `cluster` was read on, if its list holds the release.
    pub(in crate::ui) fn server_of(
        &self,
        cluster: &str,
        namespace: &str,
        name: &str,
    ) -> Option<&str> {
        let key = (name.to_owned(), namespace.to_owned());
        self.lists.get(cluster)?.releases.get(&key)?;
        self.servers.get(cluster).map(String::as_str)
    }

    fn page(&self) -> Vec<&Key> {
        let shown = self.shown();
        let start = self.page_start(shown.len());
        shown.into_iter().skip(start).take(PAGE).collect()
    }

    pub(in crate::ui) fn rows(&self) -> Vec<Row> {
        self.page()
            .into_iter()
            .map(|key| {
                Row::new(
                    key,
                    self.members
                        .iter()
                        .map(|(cluster, _)| {
                            let list = self.lists.get(cluster);
                            let missing = match list {
                                None if self.errors.contains_key(cluster) => "Unavailable",
                                None => "Not read",
                                Some(list) if list.partial.is_some() => "Unknown",
                                Some(_) => NOT_INSTALLED,
                            };
                            Cell::new(
                                cluster,
                                list.and_then(|l| l.releases.get(key)),
                                missing,
                                self.reading.contains(&(cluster.clone(), key.clone())),
                            )
                        })
                        .collect(),
                )
            })
            .collect()
    }

    /// How many releases are known to differ, and how much of the set that says: what was not
    /// compared or not read is named, never taken as the same. `shown` names a member.
    fn summary(&self, shown: impl Fn(&str) -> String) -> Option<String> {
        if self.loading || self.keys.is_empty() {
            return None;
        }
        let verdicts: Vec<_> = self.keys.iter().map(|key| self.verdict(key)).collect();
        let differ = verdicts.iter().filter(|v| v.differs).count();
        let compared = verdicts.iter().filter(|v| v.compared).count();
        let total = verdicts.len();
        let differ = match differ {
            0 if compared < total => "None known to differ".to_owned(),
            1 => "1 differs".to_owned(),
            n => format!("{n} differ"),
        };
        let releases = if total == 1 { "release" } else { "releases" };
        let mut text = format!("{differ} · {compared} of {total} {releases} compared");
        for (label, members) in [
            ("Not read", self.unread().collect::<Vec<_>>()),
            ("Partial list", self.partial().collect()),
        ] {
            if !members.is_empty() {
                let names: Vec<_> = members.into_iter().map(&shown).collect();
                text.push_str(&format!(" · {label}: {}", names.join(", ")));
            }
        }
        Some(text)
    }

    /// The members with no list.
    fn unread(&self) -> impl Iterator<Item = &str> {
        self.members
            .iter()
            .map(|(cluster, _)| cluster.as_str())
            .filter(|cluster| !self.lists.contains_key(*cluster))
    }

    /// The members whose list is only a part.
    fn partial(&self) -> impl Iterator<Item = &str> {
        self.lists
            .iter()
            .filter(|(_, list)| list.partial.is_some())
            .map(|(cluster, _)| cluster.as_str())
    }

    /// Scrolls the member columns so that column `column` is inside the view.
    fn reveal_column(&mut self, column: usize) {
        let Some((view, width)) = self.columns() else {
            return;
        };
        let offset = self.scroll.offset();
        let left = width * column as f32;
        let x = if left < -offset.x {
            -left
        } else if left + width > view - offset.x {
            view - left - width
        } else {
            return;
        };
        self.scroll.set_offset(point(x, offset.y));
    }

    fn scroll_by_column(&mut self, right: bool) {
        let Some((_, width)) = self.columns() else {
            return;
        };
        let offset = self.scroll.offset();
        let max = self.scroll.max_offset().x;
        let step = if right { -width } else { width };
        let x = (offset.x + step).clamp(-max, px(0.));
        self.scroll.set_offset(point(x, offset.y));
    }

    /// The width of the columns' view and of one column, when they overflow it.
    fn columns(&self) -> Option<(Pixels, Pixels)> {
        let max = self.scroll.max_offset().x;
        let view = self.scroll.bounds().size.width;
        (max > px(0.) && !self.members.is_empty())
            .then(|| (view, (view + max) / self.members.len() as f32))
    }
}

#[cfg(test)]
#[path = "set_helm_tests.rs"]
mod app_tests;

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::super::super::feed::FeedId;
    use flint_core::helm::{Driver, HelmError, LimitedView};

    use super::{
        CAP, Cell, List, MASK, Matrix, PAGE, Partial, Release, Row, Text, error_reason, readable,
        short,
    };

    #[test]
    fn a_member_without_a_bound_core_is_never_read() {
        let feed = |n: &str| Some(FeedId::for_test(n));
        let members = vec![
            ("a".to_owned(), feed("1")),
            ("b".to_owned(), feed("2")),
            ("c".to_owned(), None),
        ];
        let bound = BTreeMap::from([("a".to_owned(), ()), ("c".to_owned(), ())]);
        assert_eq!(readable(&members, &bound), vec!["a".to_owned()]);
    }

    fn held(cluster: &str, status: &str, chart: &str, app: &str) -> Cell {
        let release = Release {
            status: Text::new(status),
            versions: Some(Ok((Text::new(chart), Text::new(app)))),
        };
        Cell::new(cluster, Some(&release), "Not installed", false)
    }

    fn deployed(cluster: &str, chart: &str) -> Cell {
        held(cluster, "deployed", chart, "3.0")
    }

    fn marks(row: &Row) -> Vec<Option<&'static str>> {
        row.cells.iter().map(|cell| cell.mark).collect()
    }

    fn row(cells: Vec<Cell>) -> Row {
        Row::new(&("web".into(), "apps".into()), cells)
    }

    #[test]
    fn two_members_that_differ_are_both_marked_different() {
        let web = row(vec![deployed("prod", "1.0"), deployed("stage", "1.1")]);
        assert_eq!(marks(&web), [Some("Different"), Some("Different")]);
        let stage = &web.cells[1];
        assert_eq!(stage.cluster, "stage");
        assert_eq!(stage.chart, "1.1");
        assert_eq!(stage.app, "3.0");
        assert_eq!(stage.status, "deployed");
    }

    #[test]
    fn two_leading_combinations_mark_every_compared_cell_different() {
        let web = row(vec![
            deployed("a", "1.0"),
            deployed("b", "1.0"),
            deployed("c", "1.1"),
            deployed("d", "1.1"),
            deployed("e", "1.2"),
            Cell::new("f", None, "Not installed", false),
        ]);
        let different = Some("Different");
        assert_eq!(
            marks(&web),
            [
                different,
                different,
                different,
                different,
                different,
                Some("Missing")
            ]
        );
    }

    #[test]
    fn a_majority_outweighs_the_first_column_and_unknowns_do_not_vote() {
        let web = row(vec![
            deployed("a", "1.0"),
            deployed("b", "1.1"),
            deployed("c", "1.1"),
            Cell::new("d", None, "Unavailable", false),
            Cell::new("e", None, "Not installed", false),
        ]);
        assert_eq!(
            marks(&web),
            [Some("Drift"), None, None, None, Some("Missing")]
        );
    }

    #[test]
    fn app_or_status_alone_can_drift() {
        let web = row(vec![
            deployed("a", "1.0"),
            held("b", "deployed", "1.0", "3.1"),
            held("c", "failed", "1.0", "3.0"),
            deployed("d", "1.0"),
        ]);
        assert_eq!(marks(&web), [None, Some("Drift"), Some("Drift"), None]);
    }

    /// A loaded matrix of `members`, each listing releases `r0`, `r1`, … in namespace `apps`.
    fn loaded(members: &[&str], releases: usize) -> Matrix {
        let mut matrix = Matrix {
            members: members.iter().map(|m| ((*m).to_owned(), None)).collect(),
            loading: true,
            ..Default::default()
        };
        for member in members {
            let releases = (0..releases)
                .map(|i| {
                    let release = Release {
                        status: Text::new("deployed"),
                        versions: None,
                    };
                    ((format!("r{i:02}"), "apps".to_owned()), release)
                })
                .collect();
            matrix.insert(
                (*member).to_owned(),
                List {
                    partial: None,
                    releases,
                },
            );
        }
        matrix.loaded();
        matrix
    }

    #[test]
    fn opening_the_dashboard_reads_no_record_until_compare_versions() {
        let mut matrix = loaded(&["a", "b"], PAGE + 2);
        // What the list task does once the lists are in.
        assert_eq!(matrix.turn_to(0), Some(Vec::new()));
        assert_eq!(matrix.turn_to(PAGE), Some(Vec::new()));
        assert!(
            matrix.rows()[0]
                .cells
                .iter()
                .all(|c| c.note == Some("Versions not read") && c.mark.is_none())
        );

        matrix.compare = true;
        let page = matrix.turn_to(PAGE).expect("second page");
        assert_eq!(page.len(), 2 * 2, "only the visible page, from each member");
        assert!(page.iter().all(|(_, (name, _))| name.as_str() >= "r12"));
        let first = matrix.turn_to(0).expect("first page");
        assert_eq!(first.len(), PAGE * 2);
        // Only what is being read says so.
        assert_eq!(matrix.rows()[0].cells[0].note, Some("Versions not read"));
        matrix.reading = first.into_iter().collect();
        assert_eq!(matrix.rows()[0].cells[0].note, Some("Loading versions…"));
    }

    #[test]
    fn statuses_and_versions_are_cut_to_a_cap() {
        let long = "1".repeat(32 << 20);
        let cut = short(&long);
        assert_eq!(cut.chars().count(), CAP + 1);
        assert!(cut.ends_with('…'));
        assert_eq!(short("1.0\n"), "1.0 ");
        let exact = "x".repeat(CAP);
        assert_eq!(short(&exact), exact);
    }

    #[test]
    fn a_masked_version_is_hidden_and_never_votes() {
        let masked = |cluster: &str| {
            let release = Release {
                status: Text::new("deployed"),
                versions: Some(Ok((Text::new(&format!("1.0-{MASK}")), Text::new("3.0")))),
            };
            Cell::new(cluster, Some(&release), "Not installed", false)
        };
        // Two masked members would outvote the third if they counted.
        let web = row(vec![masked("a"), masked("b"), deployed("c", "2.0")]);
        assert!(web.cells.iter().all(|cell| cell.mark.is_none()));
        assert_eq!(web.cells[0].note, Some("Version hidden"));
        assert!(web.cells[0].chart.is_empty());
        let web = row(vec![
            masked("a"),
            deployed("b", "1.0"),
            deployed("c", "2.0"),
        ]);
        assert_eq!(marks(&web), [None, Some("Different"), Some("Different")]);
    }

    fn release(status: &str, chart: Option<&str>) -> Release {
        Release {
            status: Text::new(status),
            versions: chart.map(|chart| Ok((Text::new(chart), Text::new("3.0")))),
        }
    }

    /// A loaded matrix of members with these releases, `(name, namespace, status, chart)`.
    /// A member given as `None` has no list.
    type Releases<'a> = &'a [(&'a str, &'a str, &'a str, Option<&'a str>)];

    fn matrix_of(members: &[(&str, Option<Releases<'_>>)]) -> Matrix {
        let mut matrix = Matrix {
            members: members
                .iter()
                .map(|(m, _)| ((*m).to_owned(), None))
                .collect(),
            loading: true,
            ..Default::default()
        };
        for (member, releases) in members {
            let Some(releases) = releases else { continue };
            let releases = releases
                .iter()
                .map(|(name, namespace, status, chart)| {
                    let key = ((*name).to_owned(), (*namespace).to_owned());
                    (key, release(status, *chart))
                })
                .collect();
            matrix.insert(
                (*member).to_owned(),
                List {
                    partial: None,
                    releases,
                },
            );
        }
        matrix.loaded();
        matrix
    }

    fn summary(matrix: &Matrix) -> String {
        matrix.summary(str::to_owned).expect("releases")
    }

    #[test]
    fn what_was_not_compared_is_never_counted_as_the_same() {
        let same = [("web", "apps", "deployed", None)];
        let mut matrix = matrix_of(&[("a", Some(&same)), ("b", Some(&same))]);
        assert_eq!(
            summary(&matrix),
            "None known to differ · 0 of 1 release compared"
        );
        for list in matrix.lists.values_mut() {
            for held in list.releases.values_mut() {
                held.versions = release("deployed", Some("1.0")).versions;
            }
        }
        assert_eq!(summary(&matrix), "0 differ · 1 of 1 release compared");
        // A record that could not be read is not a comparison.
        let key = ("web".to_owned(), "apps".to_owned());
        let held = matrix.lists.get_mut("b").unwrap().releases.get_mut(&key);
        held.unwrap().versions = Some(Err(HelmError::Forbidden));
        assert_eq!(
            summary(&matrix),
            "None known to differ · 0 of 1 release compared"
        );
        assert_eq!(
            matrix.rows()[0].cells[1].why.as_deref(),
            Some(HelmError::Forbidden.to_string().as_str())
        );
    }

    #[test]
    fn a_member_not_read_is_named_and_is_never_the_same_or_not_installed() {
        let one = [("web", "apps", "deployed", Some("1.0"))];
        let matrix = matrix_of(&[("a", Some(&one)), ("b", None)]);
        assert_eq!(
            summary(&matrix),
            "None known to differ · 0 of 1 release compared · Not read: b"
        );
        assert_eq!(matrix.rows()[0].cells[1].note, Some("Not read"));
        // A part of a list cannot say a release is not installed.
        let mut matrix = matrix_of(&[("a", Some(&one)), ("b", Some(&[]))]);
        assert_eq!(summary(&matrix), "1 differs · 1 of 1 release compared");
        matrix.lists.get_mut("b").unwrap().partial = Partial::of(true, false, &[]);
        assert_eq!(
            summary(&matrix),
            "None known to differ · 0 of 1 release compared · Partial list: b"
        );
        assert_eq!(matrix.rows()[0].cells[1].note, Some("Unknown"));
    }

    #[test]
    fn a_member_that_may_hold_a_release_leaves_it_not_fully_compared() {
        let one = [("web", "apps", "deployed", Some("1.0"))];
        let unread = matrix_of(&[("a", Some(&one)), ("b", Some(&one)), ("c", None)]);
        assert_eq!(
            summary(&unread),
            "None known to differ · 0 of 1 release compared · Not read: c"
        );
        let mut part = matrix_of(&[("a", Some(&one)), ("b", Some(&one)), ("c", Some(&[]))]);
        part.lists.get_mut("c").unwrap().partial = Partial::of(true, false, &[]);
        assert_eq!(
            summary(&part),
            "None known to differ · 0 of 1 release compared · Partial list: c"
        );
    }

    #[test]
    fn a_status_from_a_part_of_a_list_waits_for_the_record() {
        let a = [("web", "apps", "deployed", None)];
        let b = [("web", "apps", "failed", None)];
        let mut matrix = matrix_of(&[("a", Some(&a)), ("b", Some(&b))]);
        matrix.lists.get_mut("b").unwrap().partial = Partial::of(false, true, &[]);
        assert!(summary(&matrix).starts_with("None known to differ · 0 of 1"));
        let key = ("web".to_owned(), "apps".to_owned());
        for (member, status) in [("a", "deployed"), ("b", "failed")] {
            let held = matrix.lists.get_mut(member).unwrap().releases.get_mut(&key);
            held.unwrap().versions = release(status, Some("1.0")).versions;
        }
        assert!(summary(&matrix).starts_with("1 differs · 1 of 1"));
    }

    #[test]
    fn versions_that_differ_past_the_cut_still_differ() {
        let long = "1".repeat(CAP);
        let (one, two) = (format!("{long}a"), format!("{long}b"));
        let a = [("web", "apps", "deployed", Some(one.as_str()))];
        let b = [("web", "apps", "deployed", Some(two.as_str()))];
        let matrix = matrix_of(&[("a", Some(&a)), ("b", Some(&b))]);
        let row = &matrix.rows()[0];
        assert_eq!(row.cells[0].chart, row.cells[1].chart, "drawn alike");
        assert_eq!(marks(row), [Some("Different"), Some("Different")]);
        assert_eq!(summary(&matrix), "1 differs · 1 of 1 release compared");
    }

    #[test]
    fn a_member_without_a_release_another_has_is_marked() {
        let one = [("web", "apps", "deployed", None)];
        let mut matrix = matrix_of(&[("a", Some(&one)), ("b", Some(&[]))]);
        assert_eq!(marks(&matrix.rows()[0]), [None, Some("Missing")]);
        matrix.lists.get_mut("b").unwrap().partial = Partial::of(true, false, &[]);
        assert_eq!(marks(&matrix.rows()[0]), [None, None]);
    }

    #[test]
    fn the_read_time_is_that_of_the_oldest_list() {
        let at = |s| jiff::Timestamp::from_second(s).unwrap();
        for times in [[100, 200], [200, 100]] {
            let mut matrix = Matrix::default();
            for time in times {
                matrix.listed_at(at(time));
            }
            assert_eq!(matrix.read_at, Some(at(100)));
        }
    }

    #[test]
    fn compare_versions_under_differences_reads_the_whole_page_too() {
        let a = [
            ("api", "apps", "deployed", None),
            ("web", "apps", "deployed", None),
        ];
        let b = [
            ("api", "apps", "deployed", None),
            ("web", "apps", "failed", None),
        ];
        let mut matrix = matrix_of(&[("a", Some(&a)), ("b", Some(&b))]);
        matrix.differences_only = true;
        assert_eq!(matrix.rows().len(), 1);
        assert_eq!(matrix.compare_reads().len(), 4);
        // With nothing shown it still reads.
        let mut matrix = matrix_of(&[("a", Some(&a)), ("b", Some(&a))]);
        matrix.differences_only = true;
        assert!(matrix.rows().is_empty());
        assert_eq!(matrix.compare_reads().len(), 4);
    }

    #[test]
    fn equal_names_in_two_namespaces_are_two_releases() {
        let a = [("web", "blue", "deployed", None)];
        let b = [("web", "green", "deployed", None)];
        let matrix = matrix_of(&[("a", Some(&a)), ("b", Some(&b))]);
        assert_eq!(matrix.rows().len(), 2);
        assert_eq!(summary(&matrix), "2 differ · 0 of 2 releases compared");
    }

    #[test]
    fn differences_known_from_the_lists_lead_every_page_and_can_be_shown_alone() {
        let names: Vec<_> = (0..PAGE + 3).map(|i| format!("r{i:02}")).collect();
        let list = |status: &'static str| -> Vec<(&str, &str, &str, Option<&str>)> {
            names
                .iter()
                .map(|name| {
                    let status = if *name == names[PAGE + 1] {
                        status
                    } else {
                        "deployed"
                    };
                    (name.as_str(), "apps", status, None)
                })
                .collect()
        };
        let (a, b) = (list("deployed"), list("failed"));
        let mut matrix = matrix_of(&[("a", Some(&a)), ("b", Some(&b))]);
        assert_eq!(matrix.rows()[0].name, names[PAGE + 1]);
        assert_eq!(matrix.rows()[1].name, "r00");
        assert_eq!(
            summary(&matrix),
            format!("1 differs · 0 of {} releases compared", PAGE + 3)
        );
        matrix.differences_only = true;
        let rows = matrix.rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, names[PAGE + 1]);
        assert!(!matrix.has_next());
        // Compare versions reads the rows shown, and no other.
        matrix.compare = true;
        assert_eq!(matrix.turn_to(0).expect("a page").len(), 2);
    }

    #[test]
    fn a_member_that_could_not_be_listed_says_why() {
        assert_eq!(
            error_reason(&HelmError::Forbidden),
            "Not allowed to list releases"
        );
        assert_eq!(error_reason(&HelmError::TimedOut), "Timed out");
        assert_eq!(error_reason(&HelmError::Changed), "Kubeconfig changed");
        let limited = LimitedView {
            driver: Driver::Secrets,
            read: vec!["apps".into()],
            unread: 1,
            unanswered: 0,
        };
        let partial = Partial::of(false, false, std::slice::from_ref(&limited)).unwrap();
        assert_eq!(partial.short, "Partial list: not all allowed");
        assert_eq!(partial.full, limited.note());
        let slow = Partial::of(true, true, &[]).unwrap();
        assert_eq!(slow.short, "Partial list: timed out");
        assert_eq!(Partial::of(false, false, &[]), None);
    }
}
