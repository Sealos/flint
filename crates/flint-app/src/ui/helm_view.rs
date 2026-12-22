//! A cluster's Helm releases (ADR-0004), read-only, in a dock tab: the list on the left, and the
//! selected release's details, history, masked values or manifest on the right. Every read goes
//! through the core, which reads Helm's records with the cluster's read client, held to the
//! definition this tab opened on. Closing the tab or moving the selection drops the read in
//! flight, which ends it.

use std::cell::OnceCell;
use std::ops::Range;
use std::sync::Arc;

use flint_core::ClusterId;
use flint_core::handle::CoreHandle;
use flint_core::helm::{
    Driver, HelmDetails, HelmError, HelmOutput, HelmPin, HelmQuery, HelmRelease, HelmRevision,
    LimitedView, MAX_ROWS, ReleaseRef,
};
use flint_core::telemetry::TelemetrySnapshot;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::base::input::SearchMatcher;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState, Rope};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Selectable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

#[path = "helm_marks.rs"]
mod marks;

#[path = "helm_details.rs"]
mod details;

#[path = "helm_measure.rs"]
mod measure;

#[path = "helm_link.rs"]
mod link;

pub(super) use link::Link;
use marks::{Feed, Mark};

use super::dock::{DockItem, TabKey, TabStatus};
use super::registry::{
    self, SelectFirst, SelectHelmRelease, SelectLast, SelectNext, SelectPrev, ShowHelmDetails,
    ShowHelmHistory, ShowHelmManifest, ShowHelmValues, ToggleHelmProblemsOnly,
};

const ROW_HEIGHT: f32 = 24.;
const LINE_HEIGHT: f32 = 18.;
/// At least a line of Details and the gap under it: what a page keeps of the one before.
const DETAILS_LINE: f32 = 24.;
/// Lines of a pane the automation state carries: every state read copies them.
#[cfg(any(test, feature = "automation"))]
const STATE_MAX_LINES: usize = 2000;
const PANE_LOADING: &str = "Loading…";
pub const EMPTY: &str = "No Helm releases on this cluster.";
/// Above a list the read ran out of time for.
pub const TIMED_OUT_NOTE: &str = "The cluster did not answer in time, so this list is \
                                  incomplete: releases may be missing, and a row may not be its \
                                  release's newest revision.";
pub const NO_VALUES: &str = "This release has no user-supplied values.";
/// Ends a history that leaves revisions out.
pub const HISTORY_INCOMPLETE: &str =
    "History incomplete: this release stores more revisions than Flint reads.\n";
const FILTER_HINT: &str = "Filter by name or namespace";
const NO_PROBLEM_RELEASES: &str = "No failed or stuck releases in this list.";
const NO_MATCHING_RELEASES: &str = "No release in this list matches the filter.";
const NO_MATCHING_PROBLEMS: &str =
    "No failed or stuck release matches the filter. Turn off Problems Only to see the others.";
/// Above a list whose stored objects were not all read.
const STOPPED_NOTE: &str = "Flint stopped before reading all of Helm's stored objects, so \
                            releases may be missing, and a row may not be its release's newest \
                            revision.";
/// Under [`STOPPED_NOTE`], for a list that is also cut to [`MAX_ROWS`].
const CUT_OF_READ_NOTE: &str = "Of those read, only 1000 releases are shown, failed and \
                                pending ones first. The counts are of the releases shown.";
/// Under a list cut to [`MAX_ROWS`].
const CUT_NOTE: &str = "This list is cut to 1000 releases, keeping failed and pending ones first. \
                        The counts are of the releases shown.";
/// Under a failure reason Helm stored more of than is shown.
const MORE_STORED: &str = "Helm stored more text.";
/// [`MORE_STORED`] of a release kept in a ConfigMap, which `helm` must be told.
const MORE_STORED_IN_CONFIG_MAP: &str =
    "Helm stored more text. It keeps this release in a ConfigMap.";
pub const MASK_NOTE: &str = "Secrets are masked by pattern, so one in an unusual format can get \
                             through. Chart notes are not shown.";

/// The panes of a selected release.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    Details,
    History,
    Values,
    Manifest,
}

impl Pane {
    pub const ALL: [Pane; 4] = [Pane::Details, Pane::History, Pane::Values, Pane::Manifest];

    pub fn label(self) -> &'static str {
        match self {
            Pane::Details => "Details",
            Pane::History => "History",
            Pane::Values => "Values",
            Pane::Manifest => "Manifest",
        }
    }

    fn id(self) -> &'static str {
        match self {
            Pane::Details => "helm-pane-details",
            Pane::History => "helm-pane-history",
            Pane::Values => "helm-pane-values",
            Pane::Manifest => "helm-pane-manifest",
        }
    }

    /// The pane `step` places away, wrapping around.
    fn moved(self, step: isize) -> Pane {
        let count = Self::ALL.len() as isize;
        let at = Self::ALL.iter().position(|p| *p == self).unwrap_or(0) as isize;
        Self::ALL[(at + step).rem_euclid(count) as usize]
    }

    fn query(self, release: ReleaseRef) -> HelmQuery {
        match self {
            Pane::Details => HelmQuery::Details(release),
            Pane::History => HelmQuery::History(release),
            Pane::Values => HelmQuery::Values(release),
            Pane::Manifest => HelmQuery::Manifest(release),
        }
    }
}

/// Text held once, with where each line starts: a row borrows its line when drawn, so a large
/// manifest keeps no per-row copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lines {
    text: Arc<str>,
    starts: Vec<u32>,
    /// The widest line, which sizes the horizontal scroll: measured when first drawn.
    widest: OnceCell<usize>,
}

impl Lines {
    pub fn new(text: impl Into<Arc<str>>) -> Self {
        let text: Arc<str> = text.into();
        let mut starts = vec![0];
        starts.extend(
            text.bytes()
                .enumerate()
                .filter(|(ix, byte)| *byte == b'\n' && ix + 1 < text.len())
                .map(|(ix, _)| ix as u32 + 1),
        );
        Self {
            text,
            starts,
            widest: OnceCell::new(),
        }
    }

    fn widest(&self, window: &mut Window, cx: &App) -> usize {
        *self.widest.get_or_init(|| {
            let column = f32::from(measure::text_width("0", window, cx));
            measure::widest((0..self.len()).map(|ix| self.line(ix)), column, |line| {
                f32::from(measure::text_width(line, window, cx))
            })
        })
    }

    pub fn len(&self) -> usize {
        self.starts.len()
    }

    pub fn line(&self, ix: usize) -> &str {
        let Some(&start) = self.starts.get(ix) else {
            return "";
        };
        let end = self
            .starts
            .get(ix + 1)
            .map_or(self.text.len(), |next| *next as usize);
        self.text[start as usize..end].trim_end_matches('\n')
    }
}

/// A release's details as lines of text.
pub fn details_text(d: &HelmDetails) -> String {
    let chart = match (d.chart.is_empty(), d.chart_version.is_empty()) {
        (false, false) => format!("{}-{}", d.chart, d.chart_version),
        _ => d.chart.clone(),
    };
    // The status and its reason come first: the pane draws them as a block of their own.
    let mut text: String = [
        ("Status", d.status.as_str()),
        ("Description", d.description.as_str()),
        ("Name", d.name.as_str()),
        ("Namespace", d.namespace.as_str()),
        ("Revision", &d.revision.to_string()),
        ("Chart", chart.as_str()),
        ("App version", d.app_version.as_str()),
        ("First deployed", d.first_deployed.as_str()),
        ("Last deployed", d.last_deployed.as_str()),
    ]
    .iter()
    .map(|(label, value)| format!("{label}: {}\n", one_line(value)))
    .collect();
    // An indented line after the reason is Flint's note about it, not Helm's text.
    if d.more_stored {
        let at = text
            .match_indices('\n')
            .nth(1)
            .map_or(text.len(), |(at, _)| at + 1);
        let note = if d.in_config_map {
            MORE_STORED_IN_CONFIG_MAP
        } else {
            MORE_STORED
        };
        text.insert_str(at, &format!("  {note}\n"));
    }
    text
}

/// A release's revisions, newest first, one to a line.
pub fn history_text(revisions: &[HelmRevision]) -> String {
    revisions
        .iter()
        .map(|r| {
            format!(
                "{}  {}  {}  {}  {}\n",
                r.revision,
                one_line(&r.status),
                one_line(&r.chart),
                one_line(&r.updated),
                one_line(&r.description),
            )
        })
        .collect()
}

/// `text` from a cluster, on one line: its control characters can't break a row.
pub(super) fn one_line(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// What a pane shows for a query's output.
pub fn pane_lines(pane: Pane, output: HelmOutput) -> Lines {
    match output {
        HelmOutput::Details(details) => Lines::new(details_text(&details)),
        HelmOutput::History {
            revisions,
            truncated,
        } => {
            let mut text = history_text(&revisions);
            if truncated {
                text.push_str(HISTORY_INCOMPLETE);
            }
            Lines::new(text)
        }
        HelmOutput::Text { text, .. } if text.is_empty() && pane == Pane::Values => {
            Lines::new(NO_VALUES)
        }
        HelmOutput::Text { text, .. } => Lines::new(text),
        HelmOutput::Releases { .. } => Lines::new(""),
    }
}

/// The revision a pane's output was read from.
fn read_revision(output: &HelmOutput) -> Option<u64> {
    match output {
        HelmOutput::Details(details) => Some(details.revision),
        HelmOutput::Text { revision, .. } => Some(*revision),
        HelmOutput::History { revisions, .. } => revisions.first().map(|r| r.revision),
        HelmOutput::Releases { .. } => None,
    }
}

/// What a list with no release says: that there are none only when everything was read, else
/// which part was.
fn empty_note(limited: &[LimitedView], stopped: bool) -> String {
    if limited.is_empty() {
        return if stopped {
            "No Helm releases in the stored objects read. Flint stopped before reading them all."
                .to_owned()
        } else {
            EMPTY.to_owned()
        };
    }
    let read: Vec<String> = [
        (Driver::Secrets, "Secrets"),
        (Driver::ConfigMaps, "ConfigMaps"),
    ]
    .into_iter()
    .filter_map(|(driver, objects)| {
        let Some(view) = limited.iter().find(|view| view.driver == driver) else {
            return Some(format!("{objects} across the cluster"));
        };
        let mut names = view.read.iter().take(3).cloned().collect::<Vec<_>>();
        if names.is_empty() {
            return None;
        }
        if view.read.len() > names.len() {
            names.push(format!("{} more", view.read.len() - names.len()));
        }
        Some(format!("{objects} in {}", names.join(", ")))
    })
    .collect();
    if read.is_empty() {
        return "No Helm releases found, but neither Secrets nor ConfigMaps could be read."
            .to_owned();
    }
    format!(
        "No Helm releases found in what was read: {}.",
        read.join("; ")
    )
}

/// Where the release named (namespace, name) is in `releases`.
fn position(releases: &[HelmRelease], (namespace, name): &(String, String)) -> Option<usize> {
    releases
        .iter()
        .position(|r| r.name == *name && r.namespace == *namespace)
}

/// The list's width bounds, and the most the namespace column takes of a row.
const LIST_MIN_WIDTH: f32 = 180.;
const LIST_MAX_WIDTH: f32 = 360.;
const NAMESPACE_MAX_WIDTH: f32 = 110.;

/// One row, in one line, for accessibility and tests.
pub fn release_label(r: &HelmRelease) -> String {
    format!(
        "{} in {}, revision {}, {}",
        one_line(&r.name),
        one_line(&r.namespace),
        r.revision,
        one_line(&r.status),
    )
}

/// [`release_label`], saying also that it is stuck.
fn row_label(release: &HelmRelease, mark: Mark) -> String {
    let label = release_label(release);
    if mark.is_stuck() {
        label + ", stuck"
    } else {
        label
    }
}

/// [`status_color`], with a release pending within the threshold apart from a stuck one.
fn mark_color(status: &str, mark: Mark, theme: &gpui_kit::component::Theme) -> Hsla {
    match mark {
        Mark::Pending => theme.info,
        _ => status_color(status, theme),
    }
}

/// The colour a release's status reads in: red when failed, amber while something is under way.
pub(super) fn status_color(status: &str, theme: &gpui_kit::component::Theme) -> Hsla {
    match status {
        "deployed" | "superseded" | "uninstalled" => theme.muted_foreground,
        "failed" => theme.danger,
        _ => theme.warning,
    }
}

/// A time of day in the local zone, with the date when it is not today.
pub(super) fn read_clock(at: jiff::Timestamp) -> String {
    let tz = jiff::tz::TimeZone::system();
    let local = at.to_zoned(tz.clone());
    if local.date() == jiff::Timestamp::now().to_zoned(tz).date() {
        local.strftime("%H:%M:%S").to_string()
    } else {
        local.strftime("%Y-%m-%d %H:%M:%S").to_string()
    }
}

enum Load<T> {
    Loading,
    Ready(T),
    Failed(HelmError),
}

impl<T> Load<T> {
    fn error(&self) -> Option<&HelmError> {
        match self {
            Load::Failed(error) => Some(error),
            _ => None,
        }
    }
}

struct Find {
    window: AnyWindowHandle,
    input: Entity<InputState>,
    _subscription: Subscription,
    // Use the YAML editor's matcher, retaining Helm's virtualized line rendering.
    matcher: SearchMatcher,
}

pub struct HelmView {
    this: WeakEntity<Self>,
    core: CoreHandle,
    cluster: ClusterId,
    /// Taken once, as the tab opens, even if it can't run yet. A run refused because the context
    /// changed stays refused: only a new tab pins the new definition. `None` until the core
    /// answers.
    pin: Option<Result<HelmPin, HelmError>>,
    _pinning: Task<()>,
    _problem_updates: Task<()>,
    /// What the list shown leaves out: that its read ran out of time ([`TIMED_OUT_NOTE`]), or
    /// that only some namespaces could be read ([`flint_core::helm::LimitedView::note`]).
    limited: Option<String>,
    focus: FocusHandle,
    releases: Load<Arc<[HelmRelease]>>,
    /// When `releases` was last read successfully.
    read_at: Option<jiff::Timestamp>,
    /// A list was read, ever: the tab stays on the definition it was read on.
    showed_a_list: bool,
    /// Why the latest read failed while `releases` still holds the one before it.
    read_error: Option<HelmError>,
    /// A read of the list is in flight.
    refreshing: bool,
    truncated: bool,
    /// What an empty list says ([`empty_note`]).
    empty: String,
    /// The selected release's place in `releases`; `None` when the one asked for is not there.
    selected: Option<usize>,
    /// The release (namespace, name) selected or asked for, kept across reads. Another one
    /// takes its place only when the person picks it.
    chosen: Option<(String, String)>,
    /// What the problem feed says of the releases.
    feed: Feed,
    /// The rows drawn, as places in `releases`, with every release's mark.
    rows: Arc<[usize]>,
    marks: Arc<[Mark]>,
    /// Made on the first frame, which has the window it needs.
    filter_input: Option<(Entity<InputState>, Subscription)>,
    filter: String,
    problems_only: bool,
    /// Opened from a problem count: select an open problem once a list is read.
    pick_problem: bool,
    /// The chosen release was asked for by name and is still to be shown: nothing may hide it.
    asked: bool,
    /// The filter was lifted where no window was at hand: empty its input on the next frame.
    clear_input: bool,
    /// The revision the pane's content was read from.
    read_revision: Option<u64>,
    /// Why the latest read of the pane failed while `content` still holds the one before it.
    pane_error: Option<HelmError>,
    /// The release and newer revision a pane read found and the list was read again for: once
    /// each, as a list cut short may never show it.
    list_read_for: Option<((String, String), u64)>,
    /// [`Self::list_read_for`] of the list read in flight, which counts once it succeeded.
    catching_up: Option<((String, String), u64)>,
    /// The pane shown is being read again.
    rereading: bool,
    /// The cluster's connection, as the workspace last told it.
    link: Link,
    /// A Find match (line, byte in it) to scroll sideways to on the next frame.
    reveal_column: Option<(usize, usize)>,
    details_scroll: ScrollHandle,
    pane: Pane,
    content: Load<Lines>,
    find: Option<Find>,
    list_scroll: UniformListScrollHandle,
    pane_scroll: UniformListScrollHandle,
    /// Dropped to end the run in flight.
    list_task: Option<Task<()>>,
    pane_task: Option<Task<()>>,
}

impl HelmView {
    pub fn new(core: CoreHandle, cluster: ClusterId, cx: &mut Context<Self>) -> Self {
        let _pinning = Self::pin_now(&core, &cluster, cx);
        let mut updates = core.telemetry_updates_of([cluster.as_str()]);
        let _problem_updates = cx.spawn(async move |this, cx| {
            while updates.changed().await {
                let alive = this.update(cx, |view, cx| {
                    let now = view.telemetry();
                    view.feed_read(now.as_deref(), cx);
                });
                if alive.is_err() {
                    break;
                }
            }
        });
        Self {
            this: cx.weak_entity(),
            core,
            cluster,
            pin: None,
            _pinning,
            _problem_updates,
            limited: None,
            focus: cx.focus_handle(),
            releases: Load::Loading,
            read_at: None,
            showed_a_list: false,
            read_error: None,
            refreshing: false,
            truncated: false,
            empty: EMPTY.to_owned(),
            selected: None,
            chosen: None,
            feed: Feed::default(),
            rows: Arc::default(),
            marks: Arc::default(),
            filter_input: None,
            filter: String::new(),
            problems_only: false,
            pick_problem: false,
            asked: false,
            clear_input: false,
            read_revision: None,
            pane_error: None,
            list_read_for: None,
            catching_up: None,
            rereading: false,
            link: Link::default(),
            reveal_column: None,
            details_scroll: ScrollHandle::new(),
            pane: Pane::Details,
            content: Load::Loading,
            find: None,
            list_scroll: UniformListScrollHandle::new(),
            pane_scroll: UniformListScrollHandle::new(),
            list_task: None,
            pane_task: None,
        }
    }

    /// The cluster's telemetry, only from the server this view's pin reads.
    fn telemetry(&self) -> Option<Arc<TelemetrySnapshot>> {
        match &self.pin {
            Some(Ok(pin)) => self
                .core
                .helm_telemetry(&self.cluster, pin)
                .map(|t| t.snapshot),
            _ => None,
        }
    }

    /// Takes what the problem feed says now, reading the list again when the releases it names,
    /// or hides, changed.
    fn feed_read(&mut self, snapshot: Option<&TelemetrySnapshot>, cx: &mut Context<Self>) {
        let next = self.feed.next(snapshot);
        if next == self.feed {
            return;
        }
        let read_again = self.feed.names_other_releases(&next);
        self.feed = next;
        cx.notify();
        if read_again {
            self.refresh(cx);
        }
    }

    /// How the tab is doing, as the window's state reports it.
    #[cfg(any(test, feature = "automation"))]
    pub fn status_state(&self) -> (super::view_state::TabStatusState, String) {
        use super::view_state::TabStatusState as S;
        match &self.releases {
            Load::Loading => (S::Connecting, "Loading…".to_owned()),
            Load::Failed(error) if self.is_connecting(error) => {
                (S::Connecting, "Connecting…".to_owned())
            }
            Load::Ready(_) if self.refreshing => (S::Connecting, "Reading…".to_owned()),
            Load::Ready(_) => match &self.read_error {
                Some(error) if self.is_connecting(error) => (S::Connecting, self.status_text()),
                Some(error) => (
                    S::Failed {
                        reason: error.to_string(),
                    },
                    self.status_text(),
                ),
                None => (S::Watching, self.status_text()),
            },
            Load::Failed(error) => (
                S::Failed {
                    reason: error.to_string(),
                },
                error.to_string(),
            ),
        }
    }

    /// What the list shows, one line each, as the window's state reports it: the reason helm
    /// could not read, or the releases.
    #[cfg(any(test, feature = "automation"))]
    pub fn row_labels(&self) -> Vec<String> {
        match &self.releases {
            Load::Loading => vec!["Loading…".to_owned()],
            Load::Failed(error) => vec![error.to_string()],
            Load::Ready(releases) if releases.is_empty() => vec![self.empty.clone()],
            Load::Ready(releases) => {
                let marks = self.marks_of(releases);
                marks::shown(releases, &marks, &self.filter, self.problems_only)
                    .into_iter()
                    .map(|ix| row_label(&releases[ix], marks[ix]))
                    .collect()
            }
        }
    }

    /// When the list was read, or what went wrong reading it again: the one line beside the
    /// release count. The list is read on opening and on Refresh only, so it is never "live".
    fn status_text(&self) -> String {
        let at = self.read_at.map(read_clock);
        match (&self.read_error, at) {
            (_, Some(at)) if self.refreshing => format!("Reading… (last list from {at})"),
            (_, None) if self.refreshing => "Reading…".to_owned(),
            // The time comes first so a narrow dock that cuts the line keeps it. Errors end
            // in a period already.
            (Some(error), Some(at)) if self.is_connecting(error) => {
                format!("List from {at}. Connecting…")
            }
            (Some(error), Some(at)) => format!("List from {at}. Could not read: {error}"),
            (Some(error), None) => format!("Could not read: {error}"),
            (None, Some(at)) => format!("Read at {at}"),
            (None, None) => "Not read yet".to_owned(),
        }
    }

    /// What the selected release's pane shows, as the window's state reports it.
    #[cfg(any(test, feature = "automation"))]
    pub fn view_state(&self) -> super::view_state::HelmTabState {
        let release = self
            .selected_release()
            .map(|r| format!("{}/{}", r.namespace, r.name));
        let lines = match &self.content {
            _ if release.is_none() => Vec::new(),
            Load::Loading => vec![PANE_LOADING.to_owned()],
            Load::Failed(error) => vec![error.to_string()],
            Load::Ready(lines) => (0..lines.len().min(STATE_MAX_LINES))
                .map(|ix| lines.line(ix).to_owned())
                .collect(),
        };
        let truncated = matches!(&self.content, Load::Ready(lines) if lines.len() > STATE_MAX_LINES)
            && release.is_some();
        super::view_state::HelmTabState {
            pane: self.pane.label().to_lowercase(),
            release,
            header: self.pane_header(),
            lines,
            truncated,
        }
    }

    /// Whether this view's pin can no longer read, so only a new view can.
    fn needs_reopen(&self) -> bool {
        matches!(self.pin, Some(Err(_))) || self.failed_with(&HelmError::Changed)
    }

    fn selected_release(&self) -> Option<&HelmRelease> {
        match &self.releases {
            Load::Ready(releases) => releases.get(self.selected?),
            _ => None,
        }
    }

    /// Reads with `pin` from here on, the definition the set's matrix was read on: a tab on
    /// another one drops what it showed, and every read is refused once `pin` no longer holds.
    pub(in crate::ui) fn pin_to(&mut self, pin: HelmPin, cx: &mut Context<Self>) {
        // The pin asked for as the tab opened must not take this one's place.
        self._pinning = Task::ready(());
        let pin = Ok(pin);
        if self.pin.as_ref() != Some(&pin) {
            self.pin = Some(pin);
            self.releases = Load::Loading;
            self.read_at = None;
            self.read_error = None;
            self.limited = None;
            self.refreshing = false;
            self.selected = None;
            self.list_task = None;
            self.load_pane(cx);
            self.feed = self.feed.next(self.telemetry().as_deref());
        }
        self.refresh(cx);
    }

    /// Reads the list again, then the pane shown.
    pub(in crate::ui) fn refresh(&mut self, cx: &mut Context<Self>) {
        // Before the pin is back there is nothing to read with: its arrival starts the read.
        let Some(pin) = self.pin.clone() else {
            return;
        };
        self.show_reading(cx);
        let core = self.core.clone();
        let cluster = self.cluster.clone();
        self.list_task = Some(cx.spawn(async move |this, cx| {
            let result = match pin {
                Ok(pin) => core.helm_read(&cluster, &pin, HelmQuery::List).await,
                Err(refused) => Err(refused),
            };
            let _ = this.update(cx, |view, cx| view.list_loaded(result, cx));
        }));
    }

    /// Says that the list is being read. One already read stays on screen meanwhile, and when
    /// that fails.
    fn show_reading(&mut self, cx: &mut Context<Self>) {
        if matches!(self.releases, Load::Ready(_)) {
            self.refreshing = true;
        } else {
            self.pane_task = None;
            self.releases = Load::Loading;
        }
        cx.notify();
    }

    /// The selected release, as (namespace, name).
    fn selected_name(&self) -> Option<(String, String)> {
        let release = self.selected_release()?;
        Some((release.namespace.clone(), release.name.clone()))
    }

    fn list_loaded(&mut self, result: Result<HelmOutput, HelmError>, cx: &mut Context<Self>) {
        self.refreshing = false;
        let caught_up = self.catching_up.take();
        let before = self.selected_name();
        let kept = matches!(self.releases, Load::Ready(_));
        // A list is not given up for a shorter part of one, whether or not it was part of one
        // itself: that read failed.
        let shown = match &self.releases {
            Load::Ready(releases) => releases.len(),
            _ => 0,
        };
        match result {
            Ok(HelmOutput::Releases {
                ref releases,
                timed_out: true,
                ..
            }) if releases.len() < shown => {
                self.pick_problem = false;
                self.read_error = Some(HelmError::TimedOut);
            }
            Ok(HelmOutput::Releases {
                releases,
                truncated,
                timed_out,
                stopped,
                limited,
            }) => {
                let cut = truncated && !timed_out && releases.len() >= MAX_ROWS;
                let notes: Vec<String> = timed_out
                    .then(|| TIMED_OUT_NOTE.to_owned())
                    .into_iter()
                    .chain(stopped.then(|| STOPPED_NOTE.to_owned()))
                    .chain(
                        cut.then(|| if stopped { CUT_OF_READ_NOTE } else { CUT_NOTE }.to_owned()),
                    )
                    .chain(limited.iter().map(|limited| limited.note()))
                    .collect();
                self.limited = (!notes.is_empty()).then(|| notes.join(" "));
                if caught_up.is_some() {
                    self.list_read_for = caught_up;
                }
                self.read_at = Some(jiff::Timestamp::now());
                self.showed_a_list = true;
                self.read_error = None;
                self.truncated = truncated;
                self.empty = empty_note(&limited, stopped);
                self.releases = Load::Ready(releases.clone());
                // A release already chosen is kept or missed, never swapped for another.
                self.selected = match &self.chosen {
                    Some(chosen) => position(&releases, chosen),
                    None => self.first_shown(),
                };
                if let Some(release) = self.selected.and_then(|ix| releases.get(ix)) {
                    self.chosen = Some((release.namespace.clone(), release.name.clone()));
                }
                if std::mem::take(&mut self.pick_problem) {
                    self.select_problem();
                }
                if self.selected.is_some() && std::mem::take(&mut self.asked) {
                    self.reveal_selected();
                }
                self.scroll_to_selected();
                let same = before.is_some() && before == self.selected_name();
                if same && matches!(self.content, Load::Ready(_)) {
                    self.reread_pane(cx);
                } else {
                    self.load_pane(cx);
                }
            }
            Ok(_) if kept => {
                self.pick_problem = false;
                self.read_error = Some(HelmError::BadOutput);
            }
            Ok(_) => self.releases = Load::Failed(HelmError::BadOutput),
            // A count's request ends with its read: a much later one must not move the selection.
            Err(error) if kept => {
                self.pick_problem = false;
                self.read_error = Some(error);
            }
            Err(error) => self.releases = Load::Failed(error),
        }
        cx.notify();
    }

    fn marks_of(&self, releases: &[HelmRelease]) -> Vec<Mark> {
        // A view that can't read this cluster any more takes no word about it either.
        if self.needs_reopen() {
            return marks::marks(releases, &Feed::default());
        }
        marks::marks(releases, &self.feed)
    }

    /// The releases shown, as places in the list, and every release's mark.
    fn shown(&self) -> (Vec<usize>, Vec<Mark>) {
        let Load::Ready(releases) = &self.releases else {
            return Default::default();
        };
        let marks = self.marks_of(releases);
        let shown = marks::shown(releases, &marks, &self.filter, self.problems_only);
        (shown, marks)
    }

    fn first_shown(&self) -> Option<usize> {
        self.shown().0.first().copied()
    }

    /// Selects the first open problem shown, a failed or stuck release that is not suppressed,
    /// unless the selection is one. With none open, a selection that is no problem still gives
    /// way to one that is suppressed or could not be judged.
    fn select_problem(&mut self) {
        let (shown, marks) = self.shown();
        let open = |ix: usize| matches!(marks.get(ix), Some(Mark::Failed | Mark::Stuck));
        if self.selected.is_some_and(open) {
            return;
        }
        let pick = shown.iter().copied().find(|&ix| open(ix)).or_else(|| {
            let fine = self
                .selected
                .is_some_and(|ix| !marks.get(ix).is_some_and(|m| m.is_problem()));
            shown
                .first()
                .copied()
                .filter(|&ix| fine && marks[ix].is_problem())
        });
        let Load::Ready(releases) = &self.releases else {
            return;
        };
        if let Some(ix) = pick {
            self.selected = Some(ix);
            self.chosen = releases
                .get(ix)
                .map(|r| (r.namespace.clone(), r.name.clone()));
        }
    }

    /// Lifts what hides the selected release from the list: the filter, Problems Only or both.
    fn reveal_selected(&mut self) {
        let Load::Ready(releases) = &self.releases else {
            return;
        };
        let Some(selected) = self.selected else {
            return;
        };
        let marks = self.marks_of(releases);
        if !marks::shown(releases, &marks, &self.filter, false).contains(&selected) {
            self.filter.clear();
            self.clear_input = true;
        }
        if !marks.get(selected).is_some_and(|m| m.is_problem()) {
            self.problems_only = false;
        }
        self.scroll_to_selected();
    }

    fn scroll_to_selected(&self) {
        let at = self
            .selected
            .and_then(|selected| self.shown().0.iter().position(|&ix| ix == selected));
        if let Some(at) = at {
            self.list_scroll.scroll_to_item(at, ScrollStrategy::Nearest);
        }
    }

    /// What a count of problem releases opens: only the problems, unfiltered, with one of them
    /// selected, now and again from the list being read.
    pub(in crate::ui) fn show_problems(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.problems_only = true;
        self.clear_filter(window, cx);
        self.pick_problem = true;
        self.asked = false;
        let before = self.selected;
        self.select_problem();
        if self.selected != before {
            self.load_pane(cx);
        }
        self.scroll_to_selected();
        cx.notify();
    }

    pub(in crate::ui) fn toggle_problems(&mut self, cx: &mut Context<Self>) {
        self.problems_only = !self.problems_only;
        self.pick_problem = false;
        self.scroll_to_selected();
        cx.notify();
    }

    #[cfg(test)]
    pub(in crate::ui) fn shows_problems_only(&self) -> bool {
        self.problems_only
    }

    fn set_filter(&mut self, filter: String, cx: &mut Context<Self>) {
        if filter == self.filter {
            return;
        }
        self.filter = filter;
        // A new filter starts at the top; clearing it keeps the selection in view.
        if self.filter.is_empty() {
            self.scroll_to_selected();
        } else {
            self.list_scroll.scroll_to_item(0, ScrollStrategy::Top);
        }
        cx.notify();
    }

    fn clear_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((input, _)) = &self.filter_input {
            input.update(cx, |input, cx| input.replace_all("", window, cx));
        }
        self.set_filter(String::new(), cx);
    }

    /// Esc in the filter: clears it, and when it is empty already, goes back to the releases.
    fn escape_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.filter.is_empty() {
            window.focus(&self.focus, cx);
        } else {
            self.clear_filter(window, cx);
        }
        cx.stop_propagation();
    }

    /// Moves focus to the filter over the list.
    pub(in crate::ui) fn focus_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // It is drawn only over a list with releases.
        if self.release_count() > 0
            && let Some((input, _)) = &self.filter_input
        {
            input.update(cx, |input, cx| input.focus(window, cx));
        }
    }

    /// Down in the filter: to the rows, selecting the first shown if the selection is not one.
    fn rows_from_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        let shown = self.shown().0;
        if !self.selected.is_some_and(|ix| shown.contains(&ix))
            && let Some(&first) = shown.first()
        {
            self.select(first, cx);
        }
        cx.stop_propagation();
    }

    /// Says that the release asked for is not in the list read.
    fn missing(&self) -> Option<String> {
        match (&self.releases, &self.chosen, self.selected) {
            (Load::Ready(_), Some((namespace, name)), None) if !self.refreshing => {
                // Only a whole list, read now, says a release is gone.
                let why = if self.read_error.is_some() {
                    Missing::Unread
                } else if self.truncated || self.limited.is_some() {
                    Missing::Incomplete
                } else {
                    Missing::Gone
                };
                Some(missing_note(namespace, name, why))
            }
            _ => None,
        }
    }

    /// Moves focus from an open Find input to the tab, so closing the Find (a pane switch or a
    /// refresh) does not leave the window without a focused tab.
    pub(in crate::ui) fn refocus_from_find(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(find) = &self.find
            && find.input.focus_handle(cx).is_focused(window)
        {
            window.focus(&self.focus, cx);
        }
    }

    /// Reads the selected release's pane from the top, dropping what was shown.
    fn load_pane(&mut self, cx: &mut Context<Self>) {
        if let Some(find) = self.find.take() {
            // A list read can finish without a Window. Keep the input's focus handle alive
            // until we can hand focus back, unless the user has already moved elsewhere.
            let input = find.input.focus_handle(cx);
            let helm = self.focus.clone();
            // Only for callers with no window to hand (a list read finishing); a click or key
            // hands focus back first, through `refocus_from_find`.
            cx.defer(move |cx| {
                let _ = find.window.update(cx, |_, window, cx| {
                    if input.is_focused(window) {
                        window.focus(&helm, cx);
                    }
                });
            });
        }
        self.read_revision = None;
        self.pane_error = None;
        self.rereading = false;
        self.reveal_column = None;
        self.pane_scroll.scroll_to_item(0, ScrollStrategy::Top);
        let pane_offset = self.pane_scroll.0.borrow().base_handle.clone();
        pane_offset.set_offset(point(px(0.), pane_offset.offset().y));
        self.details_scroll.set_offset(point(px(0.), px(0.)));
        match self.start_pane_read(cx) {
            Ok(true) => self.content = Load::Loading,
            Ok(false) => return,
            Err(error) => self.content = Load::Failed(error),
        }
        cx.notify();
    }

    /// Reads the pane shown again, keeping its content, place and Find until the answer is in,
    /// and also when that fails.
    fn reread_pane(&mut self, cx: &mut Context<Self>) {
        match self.start_pane_read(cx) {
            Ok(started) => self.rereading = started,
            Err(error) => {
                self.rereading = false;
                self.pane_error = Some(error);
            }
        }
        cx.notify();
    }

    /// Starts the read of the selected release's pane, in place of the one in flight. `false`
    /// when there is nothing to read, or nothing to read it with.
    fn start_pane_read(&mut self, cx: &mut Context<Self>) -> Result<bool, HelmError> {
        self.pane_task = None;
        let (Some(Ok(pin)), Some(release)) = (&self.pin, self.selected_release()) else {
            return Ok(false);
        };
        let reference = ReleaseRef::new(&release.name, &release.namespace)?;
        let pane = self.pane;
        let read = self
            .core
            .helm_read(&self.cluster, pin, pane.query(reference));
        self.pane_task = Some(cx.spawn(async move |this, cx| {
            let result = read.await;
            let lines = match result {
                Ok(output) => {
                    cx.background_spawn(async move {
                        Ok((read_revision(&output), pane_lines(pane, output)))
                    })
                    .await
                }
                Err(error) => Err(error),
            };
            let _ = this.update(cx, |view, cx| view.pane_loaded(lines, cx));
        }));
        Ok(true)
    }

    fn pane_loaded(
        &mut self,
        result: Result<(Option<u64>, Lines), HelmError>,
        cx: &mut Context<Self>,
    ) {
        self.rereading = false;
        match result {
            Ok((revision, lines)) => {
                self.read_revision = revision;
                self.pane_error = None;
                self.show_lines(lines);
                self.list_catches_up(cx);
            }
            Err(error) if matches!(self.content, Load::Ready(_)) => self.pane_error = Some(error),
            Err(error) => self.content = Load::Failed(error),
        }
        cx.notify();
    }

    /// Puts `lines` in place of the pane's content, where the reader is: an open Find goes on at
    /// the match of the same number while there are as many, else at the nearest.
    fn show_lines(&mut self, lines: Lines) {
        if matches!(&self.content, Load::Ready(shown) if shown.text == lines.text) {
            return;
        }
        if let Some(Find { matcher, .. }) = &mut self.find {
            let count = matcher.len();
            let at = matcher
                .current()
                .map(|ix| (ix, matcher.matched_ranges()[ix].start));
            matcher.update(&Rope::from(&*lines.text));
            let starts = matcher.matched_ranges();
            let goes_on_at = at.and_then(|(ix, at)| {
                let mut starts = starts.iter().map(|m| m.start);
                if starts.len() == count {
                    starts.nth(ix)
                } else {
                    starts.min_by_key(|start| start.abs_diff(at))
                }
            });
            if let Some(start) = goes_on_at {
                // Just inside it: a match that ends where it starts would be taken otherwise.
                matcher.update_cursor_by_offset(start + 1);
            }
        }
        self.reveal_column = None;
        self.content = Load::Ready(lines);
    }

    /// Reads the list again when the pane read a newer revision than the list shows.
    fn list_catches_up(&mut self, cx: &mut Context<Self>) {
        let (Some(read), Some(release)) = (self.read_revision, self.selected_release()) else {
            return;
        };
        if read <= release.revision {
            return;
        }
        let found = self.selected_name().map(|name| (name, read));
        if self.list_read_for != found {
            self.catching_up = found;
            self.refresh(cx);
        }
    }

    fn select(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Load::Ready(releases) = &self.releases else {
            return;
        };
        let Some(release) = releases.get(ix) else {
            return;
        };
        self.chosen = Some((release.namespace.clone(), release.name.clone()));
        // The person's own pick ends a count's request for a problem, or one by name.
        self.pick_problem = false;
        self.asked = false;
        if self.selected != Some(ix) {
            self.selected = Some(ix);
            self.scroll_to_selected();
            self.load_pane(cx);
        }
    }

    /// Selects the release named, now if the list holds it, else once the list is read; a list
    /// read without it says so. Until then nothing is selected.
    pub(in crate::ui) fn select_when_ready(
        &mut self,
        namespace: &str,
        name: &str,
        cx: &mut Context<Self>,
    ) {
        if self.try_select_named(namespace, name, cx) {
            self.reveal_selected();
            cx.notify();
            return;
        }
        self.asked = true;
        self.chosen = Some((namespace.to_owned(), name.to_owned()));
        self.pick_problem = false;
        self.selected = None;
        self.load_pane(cx);
        cx.notify();
    }

    /// Selects the release named, if the list holds it.
    pub(in crate::ui) fn select_named(
        &mut self,
        namespace: &str,
        name: &str,
        cx: &mut Context<Self>,
    ) {
        self.try_select_named(namespace, name, cx);
    }

    fn try_select_named(&mut self, namespace: &str, name: &str, cx: &mut Context<Self>) -> bool {
        let Load::Ready(releases) = &self.releases else {
            return false;
        };
        let Some(ix) = position(releases, &(namespace.to_owned(), name.to_owned())) else {
            return false;
        };
        self.select(ix, cx);
        true
    }

    pub(in crate::ui) fn set_pane(&mut self, pane: Pane, cx: &mut Context<Self>) {
        if self.pane != pane {
            self.pane = pane;
            self.load_pane(cx);
        }
    }

    fn release_count(&self) -> usize {
        match &self.releases {
            Load::Ready(releases) => releases.len(),
            _ => 0,
        }
    }

    /// Moves the selection `by` rows of those shown; from none, to the first or the last.
    fn step(&mut self, by: isize, cx: &mut Context<Self>) {
        let shown = self.shown().0;
        let Some(last) = shown.len().checked_sub(1) else {
            return;
        };
        let at = self
            .selected
            .and_then(|selected| shown.iter().position(|&ix| ix == selected));
        let to = match at {
            Some(at) => at.saturating_add_signed(by).min(last),
            None if by < 0 => last,
            None => 0,
        };
        self.select(shown[to], cx);
    }

    fn select_end(&mut self, last: bool, cx: &mut Context<Self>) {
        let shown = self.shown().0;
        let ix = if last { shown.last() } else { shown.first() };
        if let Some(&ix) = ix {
            self.select(ix, cx);
        }
    }

    /// Scrolls the pane a page from where it is, however it got there.
    fn page(&mut self, down: bool, window: &Window, cx: &mut Context<Self>) {
        if !matches!(self.content, Load::Ready(_)) {
            return;
        }
        let in_pixels =
            |at_base| crate::ui::text_size::at_base(at_base).to_pixels(window.rem_size());
        let (scroll, page) = if self.pane == Pane::Details {
            let scroll = self.details_scroll.clone();
            let line = in_pixels(DETAILS_LINE);
            let shown = scroll.bounds().size.height;
            let page = (shown - line).max(line).min(shown);
            (scroll, page)
        } else {
            let scroll = self.pane_scroll.0.borrow().base_handle.clone();
            let line = in_pixels(LINE_HEIGHT);
            let page = measure::page(scroll.bounds().size.height, line);
            (scroll, page)
        };
        let offset = scroll.offset();
        let y = offset.y + if down { -page } else { page };
        let least = -scroll.max_offset().y;
        scroll.set_offset(point(offset.x, y.max(least).min(px(0.))));
        cx.notify();
    }

    /// Scrolls the pane's long lines half its width.
    fn pan(&mut self, right: bool, cx: &mut Context<Self>) {
        let scroll = self.pane_scroll.0.borrow().base_handle.clone();
        let half = scroll.bounds().size.width * 0.5;
        let offset = scroll.offset();
        let x = offset.x + if right { -half } else { half };
        scroll.set_offset(point(x.max(-scroll.max_offset().x).min(px(0.)), offset.y));
        cx.notify();
    }

    fn bind_text_actions<B: registry::Bind<Self>>(bind: B) -> B {
        bind.bind::<registry::FindHelmText>(|view, _, window, cx| view.open_find(window, cx))
            .bind::<registry::CopyHelmText>(|view, _, _, cx| view.copy_text(cx))
    }

    fn bind_find_actions<B: registry::Bind<Self>>(bind: B) -> B {
        bind.bind::<registry::NextMatchInHelm>(|view, _, _, cx| view.move_match(false, cx))
            .bind::<registry::PreviousMatchInHelm>(|view, _, _, cx| view.move_match(true, cx))
            .bind::<registry::CloseHelmFind>(|view, _, window, cx| view.close_find(window, cx))
    }

    // Both actions use exactly the masked buffer from pane_lines, including its final newline.
    fn displayed_text(&self) -> Option<&str> {
        match &self.content {
            Load::Ready(lines)
                if self.selected.is_some()
                    && matches!(self.pane, Pane::Manifest | Pane::Values) =>
            {
                Some(&lines.text)
            }
            _ => None,
        }
    }

    fn copy_text(&self, cx: &mut App) {
        let text = self.displayed_text().map(str::to_owned);
        if let Some(text) = text.or_else(|| self.more_command()) {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.find.is_none() {
            let Some(text) = self.displayed_text() else {
                return;
            };
            let mut matcher = SearchMatcher::new();
            matcher.update(&Rope::from(text));
            let input = cx.new(|cx| InputState::new(window, cx).placeholder("Find…"));
            let subscription = cx.subscribe(&input, |view, input, event, cx| match event {
                InputEvent::Change => view.set_query(&input.read(cx).value(), cx),
                InputEvent::PressEnter { shift, .. } => view.move_match(*shift, cx),
                _ => {}
            });
            self.find = Some(Find {
                window: window.window_handle(),
                input,
                _subscription: subscription,
                matcher,
            });
            cx.notify();
        }
        if let Some(find) = &self.find {
            find.input.update(cx, |input, cx| {
                input.focus(window, cx);
                input.select_all(window, cx);
            });
        }
    }

    fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.find = None;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn set_query(&mut self, query: &str, cx: &mut Context<Self>) {
        if let Some(find) = &mut self.find {
            find.matcher.update_query(query, true);
            self.reveal_match(cx);
        }
    }

    fn move_match(&mut self, previous: bool, cx: &mut Context<Self>) {
        if let Some(find) = &mut self.find {
            if previous {
                find.matcher.next_back();
            } else {
                find.matcher.next();
            }
            self.reveal_match(cx);
        }
    }

    fn reveal_match(&mut self, cx: &mut Context<Self>) {
        if let (Some(find), Load::Ready(lines)) = (&self.find, &self.content)
            && let Some(index) = find.matcher.current()
        {
            let start = find.matcher.matched_ranges()[index].start;
            let line = lines
                .starts
                .partition_point(|&offset| offset as usize <= start)
                - 1;
            self.pane_scroll
                .scroll_to_item(line, ScrollStrategy::Center);
            let in_line = start - lines.starts[line] as usize;
            self.reveal_column = Some((line, in_line));
        }
        cx.notify();
    }

    /// Scrolls sideways to the Find match [`Self::reveal_match`] noted, measured as drawn.
    fn pan_to_match(&mut self, window: &mut Window, cx: &App) {
        let Some((line, at)) = self.reveal_column.take() else {
            return;
        };
        let Load::Ready(lines) = &self.content else {
            return;
        };
        let Some(before) = lines.line(line).get(..at) else {
            return;
        };
        let scroll = self.pane_scroll.0.borrow().base_handle.clone();
        let (max, width) = (scroll.max_offset().x, scroll.bounds().size.width);
        let x = measure::text_width(before, window, cx) - width * 0.5;
        scroll.set_offset(point(-x.max(px(0.)).min(max), scroll.offset().y));
    }

    fn render_find(&self, find: &Find) -> impl IntoElement {
        let count = super::log_model::match_count_text(find.matcher.len(), find.matcher.current());
        h_flex()
            .px_2()
            .py_1()
            .gap_1()
            .text_xs()
            .child(
                div().flex_1().min_w_0().child(
                    Input::new(&find.input)
                        .id("helm-find-input")
                        .xsmall()
                        .cleanable(true),
                ),
            )
            .child(
                div()
                    .id("helm-matches")
                    .aria_label(count.clone())
                    .child(count)
                    .test_support(),
            )
            .child(
                Button::new("helm-previous")
                    .ghost()
                    .xsmall()
                    .label("↑")
                    .accessibility_label("Previous match")
                    .tooltip("Previous match (Shift-Enter)")
                    .on_click(registry::on_click_in(
                        self.focus.clone(),
                        registry::PreviousMatchInHelm,
                    )),
            )
            .child(
                Button::new("helm-next")
                    .ghost()
                    .xsmall()
                    .label("↓")
                    .accessibility_label("Next match")
                    .tooltip("Next match (Enter)")
                    .on_click(registry::on_click_in(
                        self.focus.clone(),
                        registry::NextMatchInHelm,
                    )),
            )
            .child(
                Button::new("helm-close-find")
                    .ghost()
                    .xsmall()
                    .label("×")
                    .accessibility_label("Close find")
                    .tooltip("Close find (Esc)")
                    .on_click(registry::on_click_in(
                        self.focus.clone(),
                        registry::CloseHelmFind,
                    )),
            )
    }

    fn on_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let keys = &event.keystroke;
        if keys.modifiers == Modifiers::shift() && self.focus.is_focused(window) {
            match keys.key.as_str() {
                "left" => self.pan(false, cx),
                "right" => self.pan(true, cx),
                _ => return,
            }
            cx.stop_propagation();
            return;
        }
        if keys.modifiers.modified() || !self.focus.is_focused(window) {
            return;
        }
        match keys.key.as_str() {
            "left" => self.set_pane(self.pane.moved(-1), cx),
            "right" => self.set_pane(self.pane.moved(1), cx),
            "pagedown" => self.page(true, window, cx),
            "pageup" => self.page(false, window, cx),
            "r" => self.read_again(cx),
            _ => return,
        }
        cx.stop_propagation();
    }

    fn render_rows(
        &mut self,
        range: Range<usize>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let Load::Ready(releases) = &self.releases else {
            return Vec::new();
        };
        let releases = releases.clone();
        let selected = self.selected;
        let theme = cx.theme().clone();
        range
            .filter_map(|row| {
                let ix = *self.rows.get(row)?;
                let release = releases.get(ix)?;
                let mark = self.marks.get(ix).copied()?;
                let is_selected = selected == Some(ix);
                Some(
                    h_flex()
                        .id(("helm-release", row))
                        .aria_label(row_label(release, mark))
                        .h(crate::ui::text_size::at_base(ROW_HEIGHT))
                        .w_full()
                        .px_2()
                        .gap_2()
                        .text_xs()
                        .cursor_pointer()
                        .when(is_selected, |row| row.bg(theme.accent))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .child(release.name.clone()),
                        )
                        .child(
                            div()
                                .flex_none()
                                .max_w(px(NAMESPACE_MAX_WIDTH))
                                .truncate()
                                .text_color(theme.muted_foreground)
                                .child(release.namespace.clone()),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_color(mark_color(&release.status, mark, &theme))
                                .child(format!(
                                    "#{} {}{}",
                                    release.revision,
                                    one_line(&release.status),
                                    if mark.is_stuck() { " (stuck)" } else { "" },
                                )),
                        )
                        .on_click(registry::on_click(SelectHelmRelease {
                            namespace: release.namespace.clone(),
                            name: release.name.clone(),
                        }))
                        .test_support()
                        .into_any_element(),
                )
            })
            .collect()
    }

    fn render_lines(
        &mut self,
        range: Range<usize>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let Load::Ready(lines) = &self.content else {
            return Vec::new();
        };
        let theme = cx.theme();
        let matches = self
            .find
            .as_ref()
            .map(|find| find.matcher.matched_ranges())
            .unwrap_or_default();
        let current = self.find.as_ref().and_then(|find| find.matcher.current());
        range
            .map(|ix| {
                let line = lines.line(ix);
                let start = lines.starts[ix] as usize;
                let first = matches.partition_point(|m| m.start < start);
                let highlights = matches[first..]
                    .iter()
                    .take_while(|m| m.end <= start + line.len())
                    .enumerate()
                    .map(|(i, m)| {
                        (
                            m.start - start..m.end - start,
                            super::log_view::match_highlight(current == Some(first + i), theme),
                        )
                    });
                div()
                    .id(("helm-line", ix))
                    .h(crate::ui::text_size::at_base(LINE_HEIGHT))
                    .px_2()
                    .whitespace_nowrap()
                    .text_xs()
                    .font_family(theme.mono_font_family.clone())
                    .child(StyledText::new(line.to_owned()).with_highlights(highlights))
                    .into_any_element()
            })
            .collect()
    }

    fn message(&self, id: &'static str, text: String, cx: &App) -> AnyElement {
        self.colored_message(id, text, cx.theme().muted_foreground)
    }

    fn colored_message(&self, id: &'static str, text: String, color: Hsla) -> AnyElement {
        div()
            .id(id)
            .p_3()
            .text_xs()
            .text_color(color)
            .aria_label(text.clone())
            .child(text)
            .test_support()
            .into_any_element()
    }

    fn render_pane(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if let Some(note) = self.missing() {
            return self.message("helm-missing-release", note, cx);
        }
        match &self.content {
            // A release asked for that the list being read may hold.
            _ if self.selected.is_none() && self.chosen.is_some() && self.refreshing => {
                self.message("helm-pane-loading", PANE_LOADING.to_owned(), cx)
            }
            _ if self.selected.is_none() => div().into_any_element(),
            Load::Loading => self.message("helm-pane-loading", PANE_LOADING.to_owned(), cx),
            Load::Failed(error) => self.failure("helm-pane-error", error, cx),
            Load::Ready(lines) if self.pane == Pane::Details => self.render_details(lines, cx),
            Load::Ready(lines) => {
                uniform_list("helm-lines", lines.len(), cx.processor(Self::render_lines))
                    .with_width_from_item(Some(lines.widest(window, cx)))
                    .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
                    .track_scroll(&self.pane_scroll)
                    .size_full()
                    .into_any_element()
            }
        }
    }

    /// Names the release the pane is about, whatever the list is filtered to, and says how the
    /// text under it stands.
    fn pane_header(&self) -> Option<String> {
        let release = self.selected_release()?;
        let mut text = format!(
            "{}/{}",
            one_line(&release.namespace),
            one_line(&release.name)
        );
        // The revision read, which the list may not show yet, or no more.
        if let Some(revision) = self.read_revision {
            text.push_str(&format!(", revision {revision}"));
            let listed = release.revision;
            if revision > listed {
                text.push_str(&format!(", newer than the list's revision {listed}"));
            } else if revision < listed {
                text.push_str(&format!(", older than the list's revision {listed}"));
            }
        }
        match &self.pane_error {
            _ if self.rereading => text.push_str(". Reading again…"),
            Some(error) if self.is_connecting(error) => text.push_str(". Connecting…"),
            // The errors end in a period already.
            Some(error) => text.push_str(&format!(". Could not read it again: {error}")),
            None => {}
        }
        Some(text)
    }

    fn render_pane_release(&self, cx: &App) -> Option<impl IntoElement> {
        let text = self.pane_header()?;
        let failed = self
            .pane_error
            .as_ref()
            .is_some_and(|error| !self.rereading && !self.is_connecting(error));
        let color = if failed {
            cx.theme().danger
        } else {
            cx.theme().muted_foreground
        };
        let full = text.clone();
        Some(
            div()
                .id("helm-pane-release")
                .px_2()
                .py_1()
                .text_xs()
                .text_color(color)
                // One line, so an error takes no room from the text it is about.
                .truncate()
                .tooltip(move |window, cx| Tooltip::new(full.clone()).build(window, cx))
                .aria_label(text.clone())
                .child(text)
                .test_support(),
        )
    }

    /// Why the list shows no row though releases were read.
    fn no_rows_note(&self) -> &'static str {
        let Load::Ready(releases) = &self.releases else {
            return NO_MATCHING_RELEASES;
        };
        if self.filter.trim().is_empty() {
            return NO_PROBLEM_RELEASES;
        }
        let marks = self.marks_of(releases);
        let matching = marks::shown(releases, &marks, &self.filter, false);
        if self.problems_only && !matching.is_empty() {
            NO_MATCHING_PROBLEMS
        } else {
            NO_MATCHING_RELEASES
        }
    }

    fn render_filter(&self, cx: &App) -> Option<impl IntoElement> {
        let (input, _) = self.filter_input.as_ref()?;
        Some(
            h_flex()
                .gap_1()
                .px_2()
                .py_1()
                .border_b_1()
                .border_color(cx.theme().border)
                // Caught on the way down: in Values and Manifest, Esc in any input of this
                // view is bound to closing Find.
                .capture_action({
                    let view = self.this.clone();
                    move |_: &gpui_kit::component::input::Escape, window, cx| {
                        let _ = view.update(cx, |view, cx| view.escape_filter(window, cx));
                    }
                })
                .capture_action({
                    let view = self.this.clone();
                    move |_: &gpui_kit::component::input::MoveDown, window, cx| {
                        let _ = view.update(cx, |view, cx| view.rows_from_filter(window, cx));
                    }
                })
                .capture_action({
                    let view = self.this.clone();
                    move |_: &registry::CloseHelmFind, window, cx| {
                        let _ = view.update(cx, |view, cx| view.escape_filter(window, cx));
                    }
                })
                .child(
                    div().flex_1().min_w_0().child(
                        Input::new(input)
                            .id("helm-filter")
                            .aria_label(FILTER_HINT)
                            .xsmall()
                            .cleanable(true),
                    ),
                )
                .child(
                    Button::new("helm-problems-only")
                        .ghost()
                        .xsmall()
                        .label("Problems Only")
                        .selected(self.problems_only)
                        .on_click(registry::on_click(ToggleHelmProblemsOnly)),
                ),
        )
    }
}

impl DockItem for HelmView {
    fn tab_key(&self) -> TabKey {
        TabKey::Helm(self.cluster.clone())
    }

    fn tab_title(&self) -> SharedString {
        "Helm releases".into()
    }

    fn tab_tooltip(&self) -> SharedString {
        format!("Helm releases on {}, read-only.", self.cluster).into()
    }

    fn tab_status(&self) -> TabStatus {
        match self.releases {
            Load::Loading => TabStatus::Starting,
            // The pin no longer fits: opening Helm releases again must make a new view with a
            // new pin, not land on this one. Its rows stay readable.
            Load::Ready(_) if self.needs_reopen() => TabStatus::Failed,
            Load::Ready(_) if self.read_error.is_some() => TabStatus::Retrying,
            Load::Ready(_) => TabStatus::Live,
            Load::Failed(_) => TabStatus::Failed,
        }
    }

    fn tab_status_text(&self) -> String {
        match &self.releases {
            Load::Ready(_) => self.status_text(),
            _ => self.tab_status().word().to_owned(),
        }
    }

    fn tab_focus(&self) -> FocusHandle {
        self.focus.clone()
    }

    fn can_restart(&self) -> bool {
        false
    }

    /// It reads again on the definition it opened on, while that is still the cluster's.
    fn retries_when_opened(&self) -> bool {
        !self.needs_reopen()
    }

    /// It then takes the definition of now ([`Self::opened_again`]).
    fn is_as_good_as_new(&self) -> bool {
        HelmView::is_as_good_as_new(self)
    }
}

impl Render for HelmView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.filter_input.is_none() {
            let input = cx.new(|cx| InputState::new(window, cx).placeholder(FILTER_HINT));
            let changes =
                cx.subscribe_in(
                    &input,
                    window,
                    |view, input, event, window, cx| match event {
                        InputEvent::Change => {
                            let filter = input.read(cx).value().to_string();
                            view.set_filter(filter, cx);
                        }
                        // To the rows, keeping the filter.
                        InputEvent::PressEnter { .. } => window.focus(&view.focus, cx),
                        _ => {}
                    },
                );
            self.filter_input = Some((input, changes));
        }
        if std::mem::take(&mut self.clear_input)
            && let Some((input, _)) = &self.filter_input
        {
            input.update(cx, |input, cx| input.replace_all("", window, cx));
        }
        self.pan_to_match(window, cx);
        // An empty list draws no filter: focus in it goes back to the tab.
        if self.release_count() == 0
            && let Some((input, _)) = &self.filter_input
            && input.focus_handle(cx).is_focused(window)
        {
            window.focus(&self.focus, cx);
        }
        let (rows, marks) = self.shown();
        self.rows = rows.into();
        self.marks = marks.into();
        let theme = cx.theme().clone();
        let count = self.release_count();
        let summary = match (&self.releases, self.truncated) {
            (Load::Loading, _) => "Loading…".to_owned(),
            (Load::Failed(_), _) => "Helm releases".to_owned(),
            (Load::Ready(_), true) if count >= MAX_ROWS => format!("{count} releases, list cut"),
            (Load::Ready(_), true) if count == 1 => "1 release, list incomplete".to_owned(),
            (Load::Ready(_), true) => format!("{count} releases, list incomplete"),
            (Load::Ready(_), false) if count == 1 => "1 release".to_owned(),
            (Load::Ready(_), false) => format!("{count} releases"),
        };
        let summary = summary + &marks::problem_counts(&self.marks);
        let read_status = match &self.releases {
            Load::Ready(_) => self.status_text(),
            _ => String::new(),
        };
        let body =
            match &self.releases {
                Load::Loading => self
                    .message("helm-loading", "Loading…".to_owned(), cx)
                    .into_any_element(),
                Load::Failed(error) => self.render_failed_list(error, cx),
                Load::Ready(_) if count == 0 => v_flex()
                    .children(
                        self.missing()
                            .map(|note| self.message("helm-missing-release", note, cx)),
                    )
                    .child(self.message("helm-empty", self.empty.clone(), cx))
                    .into_any_element(),
                Load::Ready(_) => {
                    h_flex()
                        .flex_1()
                        .min_h_0()
                        .items_start()
                        .size_full()
                        .child(
                            v_flex()
                                // Half the dock, so a narrow one keeps room for the details.
                                .w(relative(0.5))
                                .min_w(px(LIST_MIN_WIDTH))
                                .max_w(px(LIST_MAX_WIDTH))
                                .flex_none()
                                .h_full()
                                .border_r_1()
                                .border_color(theme.border)
                                .children(self.render_filter(cx))
                                .child(if self.rows.is_empty() {
                                    let why = self.no_rows_note();
                                    self.message("helm-no-rows", why.to_owned(), cx)
                                } else {
                                    uniform_list(
                                        "helm-releases",
                                        self.rows.len(),
                                        cx.processor(Self::render_rows),
                                    )
                                    .track_scroll(&self.list_scroll)
                                    .flex_1()
                                    .min_h_0()
                                    .into_any_element()
                                }),
                        )
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .h_full()
                                .child(
                                    h_flex()
                                        .gap_1()
                                        .px_2()
                                        .py_1()
                                        .border_b_1()
                                        .border_color(theme.border)
                                        .children(Pane::ALL.map(|pane| {
                                            let button = Button::new(pane.id())
                                                .ghost()
                                                .xsmall()
                                                .label(pane.label())
                                                .selected(self.pane == pane);
                                            match pane {
                                                Pane::Details => button
                                                    .on_click(registry::on_click(ShowHelmDetails)),
                                                Pane::History => button
                                                    .on_click(registry::on_click(ShowHelmHistory)),
                                                Pane::Values => button
                                                    .on_click(registry::on_click(ShowHelmValues)),
                                                Pane::Manifest => button
                                                    .on_click(registry::on_click(ShowHelmManifest)),
                                            }
                                        })),
                                )
                                .children(self.render_pane_release(cx))
                                .when_some(self.find.as_ref(), |el, find| {
                                    el.child(self.render_find(find))
                                })
                                .child(div().flex_1().min_h_0().child(self.render_pane(window, cx)))
                                .when(matches!(self.pane, Pane::Values | Pane::Manifest), |el| {
                                    el.child(
                                        div()
                                            .id("helm-mask-note")
                                            .px_2()
                                            .py_1()
                                            .border_t_1()
                                            .border_color(theme.border)
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .aria_label(MASK_NOTE)
                                            .child(MASK_NOTE)
                                            .test_support(),
                                    )
                                }),
                        )
                        .into_any_element()
                }
            };
        v_flex()
            .id("helm-releases-view")
            .aria_label("Helm releases")
            .track_focus(&self.focus)
            .key_context(registry::HELM_TAB)
            .when(
                self.displayed_text().is_some() || self.more_command().is_some(),
                |el| {
                    let el = el.key_context(registry::HELM_TAB_TEXT);
                    Self::bind_text_actions(registry::OnView::new(el, cx)).into_element()
                },
            )
            .when(self.find.is_some(), |el| {
                Self::bind_find_actions(registry::OnView::new(el, cx)).into_element()
            })
            .on_key_down(cx.listener(Self::on_key))
            .on_action(cx.listener(|view, _: &SelectNext, _, cx| view.step(1, cx)))
            .on_action(cx.listener(|view, _: &SelectPrev, _, cx| view.step(-1, cx)))
            .on_action(cx.listener(|view, _: &SelectFirst, _, cx| view.select_end(false, cx)))
            .on_action(cx.listener(|view, _: &SelectLast, _, cx| view.select_end(true, cx)))
            .size_full()
            .child(
                h_flex()
                    .flex_wrap()
                    .px_3()
                    .py_1()
                    .gap_2()
                    .border_b_1()
                    .border_color(theme.border)
                    .text_xs()
                    .child(
                        div()
                            .id("helm-count")
                            .flex_none()
                            .text_color(theme.muted_foreground)
                            .aria_label(summary.clone())
                            .child(summary)
                            .test_support(),
                    )
                    .child(
                        div()
                            .id("helm-read-status")
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_right()
                            .text_color(
                                if self
                                    .read_error
                                    .as_ref()
                                    .is_some_and(|error| !self.is_connecting(error))
                                {
                                    theme.danger
                                } else {
                                    theme.muted_foreground
                                },
                            )
                            .aria_label(read_status.clone())
                            .when(!read_status.is_empty(), |el| {
                                let full = read_status.clone();
                                el.tooltip(move |window, cx| {
                                    Tooltip::new(full.clone()).build(window, cx)
                                })
                            })
                            .child(read_status)
                            .test_support(),
                    )
                    .when(self.displayed_text().is_some(), |el| {
                        el.child(
                            Button::new("helm-find")
                                .ghost()
                                .xsmall()
                                .label("Find")
                                .on_click(registry::on_click_in(
                                    self.focus.clone(),
                                    registry::FindHelmText,
                                )),
                        )
                        .child(
                            Button::new("helm-copy")
                                .ghost()
                                .xsmall()
                                .label("Copy")
                                .on_click(registry::on_click_in(
                                    self.focus.clone(),
                                    registry::CopyHelmText,
                                )),
                        )
                    })
                    .children(self.render_header_step()),
            )
            .when_some(self.limited.clone(), |el, note| {
                el.child(
                    div()
                        .id("helm-limited-view")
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
            })
            .child(body)
            .test_support()
    }
}

/// Why the release asked for is not in the list.
#[derive(Debug, Clone, Copy)]
enum Missing {
    Gone,
    Incomplete,
    Unread,
}

/// What the view says when the release asked for is not in the list.
fn missing_note(namespace: &str, name: &str, why: Missing) -> String {
    let release = format!("Helm release {namespace}/{name}");
    match why {
        Missing::Gone => {
            format!("{release} is not in this list. It may have been uninstalled.")
        }
        Missing::Incomplete => format!("{release} is not in this list, which is incomplete."),
        Missing::Unread => {
            format!("{release} is not in the last list read, and the list could not be read again.")
        }
    }
}

#[cfg(test)]
mod tests {
    use flint_core::helm::{
        HelmDetails, HelmError, HelmOutput, HelmRelease, HelmRevision, MASK, mask_values,
    };
    use flint_core::problems::{HelmIssue, Problem, ProblemId, ProblemKind, ProblemSubject};
    use gpui_kit::{AppContext as _, Entity, Focusable as _, TestAppContext};
    use serde_json::json;

    use crate::ui::dock::DockItem as _;
    use crate::ui::support_tests::{TestWorkspace, open_workspace};

    use super::{
        HISTORY_INCOMPLETE, HelmView, Lines, Load, NO_VALUES, Pane, TIMED_OUT_NOTE, details_text,
        history_text, pane_lines, position, release_label,
    };
    use std::sync::Arc;

    fn release(name: &str, namespace: &str) -> HelmRelease {
        HelmRelease {
            name: name.into(),
            namespace: namespace.into(),
            revision: 2,
            status: "deployed".into(),
        }
    }

    /// A release of the `demo` namespace.
    pub(super) fn release_with(name: &str, status: &str) -> HelmRelease {
        HelmRelease {
            status: status.into(),
            ..release(name, "demo")
        }
    }

    /// The feed's problem with the release `demo/name`.
    pub(super) fn helm_problem_of(name: &str, issue: HelmIssue) -> Problem {
        let mut problem = helm_problem(issue);
        problem.id.subject = ProblemSubject::HelmRelease {
            namespace: "demo".into(),
            name: name.into(),
        };
        problem
    }

    fn helm_problem(issue: HelmIssue) -> Problem {
        Problem {
            id: ProblemId {
                cluster: "c".into(),
                kind: ProblemKind::HelmRelease(issue),
                subject: ProblemSubject::HelmRelease {
                    namespace: "demo".into(),
                    name: "shop".into(),
                },
            },
            owner: None,
            owner_known: true,
            configured_hold_down: None,
            affected: 0,
            reason: None,
            since: None,
            detail: None,
        }
    }

    fn yaml(text: &str) -> HelmOutput {
        HelmOutput::Text {
            revision: 2,
            text: text.into(),
        }
    }

    fn open_helm(cx: &mut TestAppContext, t: &TestWorkspace) -> Entity<HelmView> {
        t.dispatch(
            cx,
            "workspace::ShowHelmReleases",
            json!({"cluster": "kind-beta"}),
        )
        .unwrap();
        t.workspace
            .read_with(cx, |ws, cx| ws.dock_view().read(cx).active_helm().cloned())
            .unwrap()
    }

    #[gpui_kit::test]
    async fn a_problem_updates_an_open_tab_and_clicking_it_reads_again(cx: &mut TestAppContext) {
        use crate::ui::support_tests::{WAIT, open_workspace_with};
        use flint_core::ConnectionState;
        use flint_core::problem_list::MAX_PROBLEM_ROWS;
        use flint_e2e::fake_api::{
            CONTEXT, FakeApiServer, Gvr, Options, WatchStep, helm_release_secret,
        };
        use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};

        cx.executor().allow_parking();
        let server = FakeApiServer::start_blocking(Options::default()).unwrap();
        let secrets = Gvr::core("secrets");
        let revision = |version, status: &str| {
            let record = json!({
                "name": "shop", "namespace": "demo", "version": version,
                "info": {"status": status},
            });
            server.set_object(
                &secrets,
                helm_release_secret("demo", "shop", version, status, &record),
            );
        };
        revision(1, "deployed");
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace_with(cx, dir.path(), |dir, _| {
            let path = dir.join("kubeconfig");
            server.write_kubeconfig(&path, Some("demo")).unwrap();
            vec![path]
        })
        .await;
        t.activate(cx, CONTEXT).await;
        t.wait_for_state(cx, CONTEXT, |s| matches!(s, ConnectionState::Connected(_)))
            .await;
        t.dispatch(cx, "workspace::OpenClusterOverview", json!(null))
            .unwrap();
        t.dispatch(
            cx,
            "workspace::ShowHelmReleases",
            json!({"cluster": CONTEXT}),
        )
        .unwrap();
        // The default fixtures also list demo/podinfo, which sorts before shop.
        let wait_for_release = async |cx: &mut TestAppContext, expected: &str| {
            cx.wait_for(t.window, WAIT, |window, _| {
                (0usize..)
                    .map_while(|i| window.try_find(("helm-release", i)))
                    .any(|row| row.label() == Some(expected))
            })
            .await;
        };
        wait_for_release(cx, "shop in demo, revision 1, deployed").await;

        cx.wait_for(t.window, WAIT, |_, _| {
            server.open_helm_watches(&secrets) > 0
        })
        .await;
        revision(2, "failed");
        let failed = server
            .row(&secrets, Some("demo"), "sh.helm.release.v1.shop.v2")
            .unwrap();
        server.send_watch(&secrets, WatchStep::Added(failed));
        wait_for_release(cx, "shop in demo, revision 2, failed").await;

        t.dispatch(cx, "dock::ToggleDock", json!(null)).unwrap();
        let mut problem = None;
        cx.wait_for(t.window, WAIT, |window, _| {
            problem = (0..MAX_PROBLEM_ROWS).find(|&i| {
                window.try_find(("dashboard-problem", i)).is_some_and(|e| {
                    e.label()
                        .is_some_and(|label| label.ends_with("Helm release demo/shop"))
                })
            });
            problem.is_some()
        })
        .await;
        // Another failed revision, silently: only opening the problem can reveal it.
        revision(3, "failed");
        t.click(cx, ("dashboard-problem", problem.unwrap()));
        wait_for_release(cx, "shop in demo, revision 3, failed").await;
        // The problem's release is selected, not demo/podinfo in the first row.
        let view = t
            .workspace
            .read_with(cx, |ws, cx| ws.dock_view().read(cx).active_helm().cloned())
            .unwrap();
        cx.wait_for(t.window, WAIT, |_, cx| {
            selected_release(&view, cx) == Some(("demo".into(), "shop".into()))
        })
        .await;
    }

    /// The (namespace, name) of the release `view` has selected.
    fn selected_release(view: &Entity<HelmView>, cx: &gpui_kit::App) -> Option<(String, String)> {
        let view = view.read(cx);
        let Load::Ready(releases) = &view.releases else {
            return None;
        };
        let release = releases.get(view.selected?)?;
        Some((release.namespace.clone(), release.name.clone()))
    }

    // covers UP-164: clicking an object's "managed by Helm release" line opens the cluster's Helm
    // releases with that release selected once the list is read.
    #[gpui_kit::test]
    async fn the_managed_by_line_opens_its_helm_release(cx: &mut TestAppContext) {
        use gpui_kit::test::TestWindowExt as _;

        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        t.open_pods(cx, &[("shop", "web-0", 0)]).await;
        t.dispatch(
            cx,
            "resource_list::SelectRow",
            json!({"namespace": "shop", "name": "web-0"}),
        )
        .unwrap();
        t.wait_for_element(cx, "detail").await;
        let object = json!({"apiVersion": "v1", "kind": "Pod", "metadata": {
            "name": "web-0", "namespace": "shop", "uid": "uid-web-0", "resourceVersion": "1",
            "annotations": {"meta.helm.sh/release-name": "web",
                            "meta.helm.sh/release-namespace": "shop"},
        }});
        let detail = flint_core::ObjectDetail {
            yaml: String::new(),
            object,
            managed_fields: None,
            events: Vec::new(),
            events_truncated: false,
            events_error: None,
        };
        let pane = t.detail(cx).unwrap();
        cx.update_window(t.window, |_, window, cx| {
            pane.update(cx, |pane, cx| pane.show_fetched(detail, window, cx))
        })
        .unwrap();
        cx.run_until_parked();
        assert!(t.find(cx, "detail-managed-by").is_some());

        // Clicked, and the list fed, before the test parks: the new tab's pin, which this
        // cluster's core cannot give, may come back then, and its failed read use up the request.
        cx.update_window(t.window, |_, window, cx| {
            window.render_frame(cx);
            window.click("detail-managed-by", cx);
        })
        .unwrap();
        cx.update_window(t.window, |_, _, cx| {
            let view = t
                .workspace
                .read(cx)
                .dock_view()
                .read(cx)
                .active_helm()
                .cloned()
                .expect("the Helm releases tab is open");
            view.update(cx, |view, cx| {
                assert_eq!(view.cluster, "kind-alpha");
                assert_eq!(view.chosen, Some(("shop".into(), "web".into())));
                view.list_loaded(
                    Ok(HelmOutput::Releases {
                        releases: [release("api", "shop"), release("web", "shop")].into(),
                        truncated: false,
                        timed_out: false,
                        stopped: false,
                        limited: Vec::new(),
                    }),
                    cx,
                );
            });
            assert_eq!(
                selected_release(&view, cx),
                Some(("shop".into(), "web".into()))
            );
        })
        .unwrap();
    }

    // A failed read leaves the last list on screen, says when it was read and why the new read
    // failed; a good read clears the error. The list is never called "Live".
    #[gpui_kit::test]
    async fn a_failed_read_keeps_the_last_list_and_says_so(cx: &mut TestAppContext) {
        use crate::ui::dock::TabStatus;
        use crate::ui::view_state::TabStatusState;

        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let view = open_helm(cx, &t);
        let list = || HelmOutput::Releases {
            releases: [release("web", "demo")].into(),
            truncated: false,
            timed_out: false,
            stopped: false,
            limited: Vec::new(),
        };
        view.update(cx, |view, cx| view.list_loaded(Ok(list()), cx));
        let (state, status, text) = view.read_with(cx, |view, _| {
            (view.status_state(), view.tab_status(), view.status_text())
        });
        assert!(matches!(state.0, TabStatusState::Watching), "{state:?}");
        assert!(text.starts_with("Read at "), "{text}");
        assert_ne!(state.1, "Live");
        assert_eq!(status, TabStatus::Live);

        view.update(cx, |view, cx| view.list_loaded(Err(HelmError::NotRead), cx));
        let (state, status) =
            view.read_with(cx, |view, _| (view.status_state(), view.tab_status()));
        assert!(
            matches!(state.0, TabStatusState::Failed { .. }),
            "{state:?}"
        );
        assert!(
            state.1.contains(&HelmError::NotRead.to_string()),
            "{state:?}"
        );
        let at = view.read_with(cx, |view, _| super::read_clock(view.read_at.unwrap()));
        assert_eq!(
            state.1,
            format!("List from {at}. Could not read: {}", HelmError::NotRead),
        );
        assert!(!state.1.contains(".."), "{state:?}");
        assert_eq!(status, TabStatus::Retrying);
        assert!(crate::ui::dock_model::reopens(status, false));

        // Reading again says so, with the old list's time, not the old error.
        view.update(cx, |view, _| view.refreshing = true);
        let text = view.read_with(cx, |view, _| view.status_text());
        assert_eq!(text, format!("Reading… (last list from {at})"));
        view.update(cx, |view, _| view.refreshing = false);

        // A pin that no longer fits keeps the rows but is never reused for a reopen.
        view.update(cx, |view, cx| view.list_loaded(Err(HelmError::Changed), cx));
        let (status, rows) = view.read_with(cx, |view, _| (view.tab_status(), view.row_labels()));
        assert_eq!(status, TabStatus::Failed);
        assert!(!crate::ui::dock_model::reopens(status, false));
        assert!(rows[0].contains("deployed"), "{rows:?}");
        view.update(cx, |view, cx| view.list_loaded(Err(HelmError::NotRead), cx));
        let status = view.read_with(cx, |view, _| view.tab_status());
        assert_eq!(status, TabStatus::Retrying);
        let rows = view.read_with(cx, |view, _| view.row_labels());
        assert_eq!(rows.len(), 1);
        assert!(rows[0].contains("deployed"), "{rows:?}");

        view.update(cx, |view, cx| view.list_loaded(Ok(list()), cx));
        let state = view.read_with(cx, |view, _| view.status_state());
        assert!(matches!(state.0, TabStatusState::Watching), "{state:?}");
    }

    #[test]
    fn every_helm_text_action_is_bound() {
        use crate::ui::registry::{Scope, tests::assert_binds_scope};
        assert_binds_scope(Scope::Helm, |names| {
            HelmView::bind_find_actions(HelmView::bind_text_actions(names))
        });
    }

    /// The first and last line the pane shows whole, at the default text size.
    fn whole_lines(view: &HelmView) -> (usize, usize) {
        let scroll = view.pane_scroll.0.borrow().base_handle.clone();
        let top = f32::from(-scroll.offset().y);
        let bottom = top + f32::from(scroll.bounds().size.height);
        let line = super::LINE_HEIGHT;
        let last = (bottom / line + 0.01).floor() as usize;
        ((top / line - 0.01).ceil() as usize, last.saturating_sub(1))
    }

    fn show_text(
        cx: &mut TestAppContext,
        t: &TestWorkspace,
        pane: Pane,
        text: &str,
    ) -> Entity<HelmView> {
        let view = open_helm(cx, t);
        let focus = view.update(cx, |view, cx| {
            view._pinning = gpui_kit::Task::ready(());
            view.pin = None;
            view.list_task = None;
            view.pane_task = None;
            view.releases = Load::Ready([release("web", "demo")].into());
            view.selected = Some(0);
            view.pane = pane;
            view.content = Load::Ready(pane_lines(pane, yaml(text)));
            cx.notify();
            view.tab_focus()
        });
        cx.update_window(t.window, |_, window, cx| window.focus(&focus, cx))
            .unwrap();
        assert!(t.find(cx, "helm-mask-note").is_some());
        view
    }

    fn show_focused_find(cx: &mut TestAppContext, t: &TestWorkspace) -> Entity<HelmView> {
        let view = show_text(cx, t, Pane::Manifest, "kind: ConfigMap");
        t.press(cx, "secondary-f");
        cx.update_window(t.window, |_, window, cx| {
            let find = view.read(cx).find.as_ref().unwrap();
            assert!(find.input.focus_handle(cx).is_focused(window));
        })
        .unwrap();
        view
    }

    fn assert_helm_focused(cx: &mut TestAppContext, t: &TestWorkspace, view: &Entity<HelmView>) {
        cx.run_until_parked();
        assert!(t.find(cx, "helm-matches").is_none());
        cx.update_window(t.window, |_, window, cx| {
            assert!(view.read(cx).focus.is_focused(window));
        })
        .unwrap();
    }

    #[gpui_kit::test]
    async fn switching_panes_returns_find_focus_to_helm(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let view = show_focused_find(cx, &t);
        t.click(cx, "helm-pane-history");
        assert_helm_focused(cx, &t, &view);
    }

    /// A list read that leaves another release selected, so the pane starts over.
    fn finish_refresh(cx: &mut TestAppContext, view: &Entity<HelmView>) {
        let list = listed(vec![release_with("api", "deployed")]);
        view.update(cx, |view, cx| view.list_loaded(Ok(list), cx));
    }

    #[gpui_kit::test]
    async fn refreshing_returns_find_focus_to_helm(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let view = show_focused_find(cx, &t);
        finish_refresh(cx, &view);
        assert_helm_focused(cx, &t, &view);
    }

    #[gpui_kit::test]
    async fn refreshing_after_leaving_find_keeps_workspace_focus(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let view = show_focused_find(cx, &t);
        t.focus_workspace(cx);
        assert!(t.find(cx, "helm-matches").is_some());
        finish_refresh(cx, &view);
        assert!(t.find(cx, "helm-matches").is_none());
        cx.update_window(t.window, |_, window, cx| {
            let focus = t.workspace.read(cx).focus_handle_for_tests();
            assert!(focus.is_focused(window));
        })
        .unwrap();
    }

    #[gpui_kit::test]
    async fn manifest_copy_and_find_use_only_the_displayed_secret(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let secret = "hidden-credential-123";
        let masked = flint_core::helm::mask_manifest(&format!(
            "apiVersion: v1\nkind: Secret\nmetadata:\n  name: web\nstringData:\n  key: {secret}\n"
        ));
        assert!(masked.contains(MASK));
        let view = show_text(cx, &t, Pane::Manifest, &masked);
        assert!(t.available(cx).contains(&"helm::FindHelmText"));
        t.press_key_of(cx, "helm::CopyHelmText");
        let copy = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .unwrap();
        assert_eq!(copy, masked);
        assert!(!copy.contains(secret));

        t.press(cx, "secondary-f");
        assert!(t.find(cx, "helm-matches").is_some());
        t.type_text(cx, secret);
        assert_eq!(t.label(cx, "helm-matches").as_deref(), Some("No matches"));
        t.press(cx, "secondary-f");
        t.type_text(cx, MASK);
        assert_eq!(t.label(cx, "helm-matches").as_deref(), Some("1 of 1"));
        t.press(cx, "escape");
        assert!(view.read_with(cx, |view, _| view.find.is_none()));
    }

    #[gpui_kit::test]
    async fn find_visits_each_occurrence_and_wraps_in_both_directions(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let text = format!("é: Web web\n{}name: web\n", "\n".repeat(100));
        let view = show_text(cx, &t, Pane::Values, &text);
        t.click(cx, "helm-find");
        assert!(t.find(cx, "helm-matches").is_some());
        t.type_text(cx, "web");
        let check = |cx: &mut TestAppContext, count: &str, line| {
            assert_eq!(t.label(cx, "helm-matches").as_deref(), Some(count));
            let (first, last) = view.read_with(cx, |view, _| whole_lines(view));
            assert!((first..=last).contains(&line), "{line} in {first}..={last}");
        };
        check(cx, "1 of 3", 0);
        t.press(cx, "enter");
        check(cx, "2 of 3", 0);
        t.press_key_of(cx, "helm::NextMatchInHelm");
        check(cx, "3 of 3", 101);
        t.press_key_of(cx, "helm::NextMatchInHelm");
        check(cx, "1 of 3", 0);
        t.press_key_of(cx, "helm::PreviousMatchInHelm");
        check(cx, "3 of 3", 101);
        t.press(cx, "shift-enter");
        check(cx, "2 of 3", 0);
        t.click(cx, "helm-copy");
        assert_eq!(
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some(text.as_str())
        );
        view.update(cx, |view, cx| view.set_pane(Pane::History, cx));
        assert!(t.find(cx, "helm-matches").is_none());
        assert!(!t.available(cx).contains(&"helm::CopyHelmText"));
    }

    #[gpui_kit::test]
    async fn the_dock_state_reports_each_helm_pane(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let view = open_helm(cx, &t);
        let details = HelmDetails {
            name: "web".into(),
            namespace: "demo".into(),
            status: "deployed".into(),
            ..HelmDetails::default()
        };
        let history = [HelmRevision {
            revision: 2,
            status: "deployed".into(),
            chart: "web-1.0".into(),
            updated: "now".into(),
            description: "Upgrade complete".into(),
        }];
        const SECRET: &str = "example-unmasked-helm-password";
        let masked = mask_values(json!({"password": SECRET})).unwrap();
        assert!(masked.contains(MASK));
        let details_display = details_text(&details);
        let history_display = history_text(&history);
        let manifest_yaml = "apiVersion: v1\n\nkind: ConfigMap\n";
        let details = HelmOutput::Details(details.into());
        let history = HelmOutput::History {
            revisions: history.into(),
            truncated: false,
        };
        let values = yaml(masked.as_str());
        let manifest = yaml(manifest_yaml);

        for (pane, label, output, text) in [
            (Pane::Details, "details", details, details_display.as_str()),
            (Pane::History, "history", history, history_display.as_str()),
            (Pane::Values, "values", values, masked.as_str()),
            (Pane::Manifest, "manifest", manifest, manifest_yaml),
        ] {
            view.update(cx, |view, _| {
                view.releases = Load::Ready([release("web", "demo")].into());
                view.selected = Some(0);
                view.pane = pane;
                view.content = Load::Ready(pane_lines(pane, output));
            });
            let state = cx
                .update_window(t.window, |_, window, cx| {
                    t.workspace.update(cx, |ws, cx| ws.view_state(window, cx))
                })
                .unwrap();
            let tab = state
                .dock
                .tabs
                .iter()
                .find(|t| t.kind == "helm_releases")
                .unwrap();
            let helm = tab.helm.as_ref().unwrap();
            assert_eq!(helm.pane, label);
            assert_eq!(helm.release.as_deref(), Some("demo/web"));
            assert_eq!(helm.lines, text.lines().collect::<Vec<_>>(), "{label}");
            assert!(!serde_json::to_string(tab).unwrap().contains(SECRET));
        }
    }

    #[gpui_kit::test]
    async fn the_helm_pane_state_reports_messages_for_the_selected_release(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let view = open_helm(cx, &t);
        view.update(cx, |view, _| {
            view.releases = Load::Ready([release("web", "demo")].into());
            view.selected = Some(0);
            view.content = Load::Loading;
            assert_eq!(view.view_state().lines, ["Loading…"]);

            let error = HelmError::NotRead;
            let message = error.to_string();
            view.content = Load::Failed(error);
            assert_eq!(view.view_state().lines, [message]);

            let long = "x\n".repeat(super::STATE_MAX_LINES + 5);
            view.content = Load::Ready(Lines::new(long));
            let state = view.view_state();
            assert_eq!(state.lines.len(), super::STATE_MAX_LINES);
            assert!(state.truncated);

            view.selected = None;
            let state = view.view_state();
            assert_eq!(state.release, None);
            assert!(state.lines.is_empty());
        });
    }

    // The action opens one tab per cluster, and the tab answers with releases or says why not.
    #[gpui_kit::test]
    async fn the_action_opens_the_tab_and_says_why_it_cannot_read(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use crate::ui::registry::ActionError;
        use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};

        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        assert!(matches!(
            t.dispatch(
                cx,
                "workspace::ShowHelmReleases",
                json!({"cluster": "nope"})
            ),
            Err(ActionError::Rejected { .. })
        ));
        for _ in 0..2 {
            t.dispatch(
                cx,
                "workspace::ShowHelmReleases",
                json!({"cluster": "kind-beta"}),
            )
            .unwrap();
            t.wait_for_element(cx, "helm-releases-view").await;
        }
        // No `helm` is needed: the tab answers whether or not this machine has one.
        cx.wait_for(t.window, crate::ui::support_tests::WAIT, |window, _| {
            window.try_find("helm-error").is_some()
                || window.try_find("helm-empty").is_some()
                || window
                    .try_find("helm-count")
                    .is_some_and(|e| e.label().is_some_and(|l| l != "Loading…"))
        })
        .await;
    }

    // A list that could not be read at all is a red failed tab with the reason.
    #[gpui_kit::test]
    async fn a_list_that_fails_is_a_failed_tab(cx: &mut gpui_kit::TestAppContext) {
        use crate::ui::dock::TabStatus;
        use crate::ui::support_tests::WAIT;
        use crate::ui::view_state::TabStatusState;
        use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};

        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        t.dispatch(
            cx,
            "workspace::ShowHelmReleases",
            json!({"cluster": "kind-beta"}),
        )
        .unwrap();
        t.wait_for_element(cx, "helm-releases-view").await;
        cx.wait_for(t.window, WAIT, |window, _| {
            window.try_find("helm-error").is_some()
                || window.try_find("helm-empty").is_some()
                || window
                    .try_find("helm-count")
                    .is_some_and(|e| e.label().is_some_and(|l| l != "Loading…"))
        })
        .await;
        let view = t
            .workspace
            .read_with(cx, |ws, cx| ws.dock_view().read(cx).active_helm().cloned())
            .unwrap();

        view.update(cx, |view, cx| {
            view.releases = Load::Loading;
            view.list_loaded(Err(HelmError::NotRead), cx)
        });
        t.wait_for_element(cx, "helm-error").await;
        assert_eq!(
            t.label(cx, "helm-error").as_deref(),
            Some(HelmError::NotRead.to_string().as_str())
        );
        let (state, status) =
            view.read_with(cx, |view, _| (view.status_state(), view.tab_status()));
        assert!(
            matches!(state.0, TabStatusState::Failed { .. }),
            "{state:?}"
        );
        assert_eq!(status, TabStatus::Failed);
    }

    // A tab that could not read at first stays on the definition it opened on: a refresh after
    // the context moved to another server is refused and reads nothing there.
    #[gpui_kit::test]
    async fn a_refresh_does_not_adopt_a_new_server(cx: &mut gpui_kit::TestAppContext) {
        use crate::ui::support_tests::{WAIT, kubeconfig_yaml, open_workspace_with};
        use flint_core::ConnectionState;
        use flint_core::helm::HelmError;
        use flint_e2e::fake_api::{CONTEXT, FakeApiServer, Options};
        use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};

        let server = FakeApiServer::start_blocking(Options::default()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("kubeconfig");
        let path = file.clone();
        let t = open_workspace_with(cx, dir.path(), move |_, servers| {
            std::fs::write(&path, kubeconfig_yaml(&[(CONTEXT, &servers.refused)])).unwrap();
            vec![path]
        })
        .await;
        t.dispatch(
            cx,
            "workspace::ShowHelmReleases",
            json!({ "cluster": CONTEXT }),
        )
        .unwrap();
        t.wait_for_element(cx, "helm-error").await;

        server.write_kubeconfig(&file, Some("demo")).unwrap();
        let core = t.model.read_with(cx, |model, _| model.core().clone());
        core.reload_kubeconfig().await.unwrap();
        t.activate(cx, CONTEXT).await;
        t.wait_for_state(cx, CONTEXT, |s| matches!(s, ConnectionState::Connected(_)))
            .await;

        t.dispatch(cx, "workspace::RefreshHelmReleases", json!({}))
            .unwrap();
        let changed = HelmError::Changed.to_string();
        cx.wait_for(t.window, WAIT, move |window, _| {
            window
                .try_find("helm-error")
                .is_some_and(|e| e.label() == Some(changed.as_str()))
        })
        .await;
        // Every Helm read starts with a list of Helm's records (`owner=helm`) or a fetch of one
        // by name. Other views may list Secrets once the context connects; Helm's never do. The
        // problem feed watches Helm's records' metadata on whatever it is connected to, and its
        // lists take 500 to a page, the Helm view's 250: those are not the view's reads.
        const FEED_PAGE: usize = 500;
        let storage = [
            flint_e2e::fake_api::Gvr::core("secrets"),
            flint_e2e::fake_api::Gvr::core("configmaps"),
        ];
        let helm_reads = server
            .requests()
            .iter()
            .filter(|r| storage.iter().any(|gvr| r.is_about(gvr)))
            .filter(|r| {
                r.verb != flint_e2e::fake_api::Verb::Watch
                    && r.parsed_query().limit != Some(FEED_PAGE)
            })
            .filter(|r| {
                r.path.contains("/sh.helm.release.v1.")
                    || r.parsed_query()
                        .label_selector
                        .is_some_and(|s| s.contains("owner=helm"))
            })
            .count();
        assert_eq!(helm_reads, 0, "Helm read on the new server");
    }

    // A limited view says what it leaves out, with an accessible name, and blocks nothing; a
    // full list read after it clears the note.
    #[gpui_kit::test]
    async fn the_view_says_when_it_is_limited(cx: &mut gpui_kit::TestAppContext) {
        use flint_core::helm::{Driver, LimitedView};
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let view = seeded(cx, &t, Vec::new());
        let secrets = LimitedView {
            driver: Driver::Secrets,
            read: vec!["demo".to_owned()],
            unread: 3,
            unanswered: 0,
        };
        let config_maps = LimitedView {
            driver: Driver::ConfigMaps,
            read: Vec::new(),
            unread: 4,
            unanswered: 0,
        };
        let list = |limited: Vec<LimitedView>| HelmOutput::Releases {
            releases: [release("web", "demo")].into(),
            truncated: false,
            timed_out: false,
            stopped: false,
            limited,
        };
        view.update(cx, |view, cx| {
            view.list_loaded(Ok(list(vec![secrets.clone(), config_maps.clone()])), cx)
        });
        t.wait_for_element(cx, "helm-limited-view").await;
        assert_eq!(
            t.label(cx, "helm-limited-view"),
            Some(format!("{} {}", secrets.note(), config_maps.note()))
        );
        t.wait_for_element(cx, "helm-refresh").await;
        view.update(cx, |view, cx| view.list_loaded(Ok(list(Vec::new())), cx));
        let cleared = view.read_with(cx, |view, _| view.limited.is_none());
        assert!(cleared);
    }

    // covers #1339: opening a failed release from a problem row selects that release, whether
    // the list is read before or after the request.
    #[gpui_kit::test]
    async fn a_requested_release_is_selected_when_the_list_arrives(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let view = open_helm(cx, &t);
        t.wait_for_element(cx, "helm-releases-view").await;
        let list = || HelmOutput::Releases {
            releases: [
                release("api", "demo"),
                release("web", "demo"),
                release("web", "other"),
            ]
            .into(),
            truncated: false,
            timed_out: false,
            stopped: false,
            limited: Vec::new(),
        };
        let selected = |cx: &mut gpui_kit::TestAppContext| {
            view.read_with(cx, |view, _| {
                view.selected
                    .and_then(|ix| match &view.releases {
                        Load::Ready(releases) => releases.get(ix).cloned(),
                        _ => None,
                    })
                    .map(|r| (r.namespace, r.name))
            })
        };

        view.update(cx, |view, cx| {
            view.releases = Load::Loading;
            view.select_when_ready("other", "web", cx);
            view.list_loaded(Ok(list()), cx);
        });
        assert_eq!(selected(cx), Some(("other".into(), "web".into())));

        view.update(cx, |view, cx| view.select_when_ready("demo", "web", cx));
        assert_eq!(selected(cx), Some(("demo".into(), "web".into())));

        // A release the list lacks selects nothing, and the view says it is missing.
        view.update(cx, |view, cx| {
            view.select_when_ready("demo", "gone", cx);
            view.list_loaded(Ok(list()), cx);
        });
        assert_eq!(selected(cx), None);
        t.wait_for_element(cx, "helm-missing-release").await;
        assert_eq!(
            t.label(cx, "helm-missing-release").as_deref(),
            Some("Helm release demo/gone is not in this list. It may have been uninstalled.")
        );
        // Asking for one it holds clears the note; reading again keeps it.
        view.update(cx, |view, cx| view.select_when_ready("demo", "api", cx));
        assert!(view.read_with(cx, |view, _| view.missing().is_none()));
        view.update(cx, |view, cx| {
            view.select_when_ready("demo", "gone", cx);
            view.list_loaded(Ok(list()), cx);
            view.list_loaded(Ok(list()), cx);
            assert!(view.missing().is_some());
            assert_eq!(view.selected, None);
        });
    }

    #[gpui_kit::test]
    async fn a_requested_release_missing_from_the_cached_list_is_selected_on_refresh(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let view = open_helm(cx, &t);
        t.wait_for_element(cx, "helm-releases-view").await;
        let list = |names: &[&str]| HelmOutput::Releases {
            releases: names.iter().map(|name| release(name, "demo")).collect(),
            truncated: false,
            timed_out: false,
            stopped: false,
            limited: Vec::new(),
        };

        view.update(cx, |view, cx| {
            view.list_loaded(Ok(list(&["api"])), cx);
            view.refreshing = true;
            view.select_when_ready("demo", "web", cx);
            // Not the release asked for, so not the one shown.
            assert_eq!(view.selected, None);
            assert!(view.missing().is_none(), "the read may still hold it");
            view.list_loaded(Ok(list(&["api", "web"])), cx);
            assert_eq!(view.selected, Some(1));

            view.select_when_ready("demo", "api", cx);
            assert_eq!(view.selected, Some(0));

            view.select_when_ready("demo", "missing", cx);
            view.list_loaded(Err(HelmError::NotRead), cx);
            assert_eq!(view.selected, None);
            assert_eq!(
                view.missing().as_deref(),
                Some(
                    "Helm release demo/missing is not in the last list read, and the list \
                     could not be read again."
                )
            );
        });
    }

    // A read that ran out of time shows its rows and says they are not all; a longer list read
    // in time is kept instead, and a later whole one clears the note.
    #[gpui_kit::test]
    async fn the_view_says_when_the_list_ran_out_of_time(cx: &mut gpui_kit::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let view = open_helm(cx, &t);
        t.wait_for_element(cx, "helm-releases-view").await;
        let list = |names: &[&str], timed_out: bool| HelmOutput::Releases {
            releases: names.iter().map(|name| release(name, "demo")).collect(),
            truncated: timed_out,
            timed_out,
            stopped: false,
            limited: Vec::new(),
        };

        view.update(cx, |view, cx| {
            view.releases = Load::Loading;
            view.list_loaded(Ok(list(&["web"], true)), cx)
        });
        t.wait_for_element(cx, "helm-limited-view").await;
        assert_eq!(
            t.label(cx, "helm-limited-view").as_deref(),
            Some(TIMED_OUT_NOTE)
        );
        assert_eq!(
            t.label(cx, "helm-count").as_deref(),
            Some("1 release, list incomplete")
        );

        view.update(cx, |view, cx| {
            view.list_loaded(Ok(list(&["api", "web"], false)), cx)
        });
        let (rows, note) = view.read_with(cx, |view, _| (view.row_labels(), view.limited.clone()));
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(note, None);

        view.update(cx, |view, cx| {
            view.list_loaded(Ok(list(&["api"], true)), cx)
        });
        let (rows, note, text) = view.read_with(cx, |view, _| {
            (view.row_labels(), view.limited.clone(), view.status_text())
        });
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(note, None);
        assert!(
            text.ends_with(&format!("Could not read: {}", HelmError::TimedOut)),
            "{text}"
        );

        // Part of a list that holds more than what is shown replaces it.
        view.update(cx, |view, cx| {
            view.list_loaded(Ok(list(&["api", "db", "web"], true)), cx)
        });
        let (rows, note) = view.read_with(cx, |view, _| (view.row_labels(), view.limited.clone()));
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert_eq!(note.as_deref(), Some(TIMED_OUT_NOTE));

        // So is a longer part of one, by a shorter part of another, and so is its selection.
        view.update(cx, |view, cx| view.select(2, cx));
        view.update(cx, |view, cx| {
            view.list_loaded(Ok(list(&["api"], true)), cx)
        });
        let (rows, selected, text) = view.read_with(cx, |view, _| {
            (view.row_labels(), view.selected, view.status_text())
        });
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert_eq!(selected, Some(2));
        assert!(
            text.ends_with(&format!("Could not read: {}", HelmError::TimedOut)),
            "{text}"
        );
    }

    // A history that leaves revisions out says so after its last row.
    #[test]
    fn an_incomplete_history_says_so() {
        let revisions: Arc<[HelmRevision]> = [HelmRevision {
            revision: 3,
            updated: String::new(),
            status: "deployed".to_owned(),
            chart: "web-1.0.0".to_owned(),
            description: "Deployed.".to_owned(),
        }]
        .into();
        let lines = pane_lines(
            Pane::History,
            HelmOutput::History {
                revisions: revisions.clone(),
                truncated: true,
            },
        );
        assert_eq!(lines.line(1), HISTORY_INCOMPLETE.trim_end());
        let complete = pane_lines(
            Pane::History,
            HelmOutput::History {
                revisions,
                truncated: false,
            },
        );
        assert!(complete.line(1).is_empty());
    }

    #[test]
    fn lines_borrow_from_one_text() {
        let lines = Lines::new("a: 1\n\nb: 2\n");
        assert_eq!(lines.len(), 3);
        assert_eq!(lines.line(0), "a: 1");
        assert_eq!(lines.line(1), "");
        assert_eq!(lines.line(2), "b: 2");
        assert_eq!(lines.line(3), "");
        assert_eq!(Lines::new("").len(), 1);
    }

    #[test]
    fn panes_wrap_with_the_arrow_keys() {
        assert_eq!(Pane::Details.moved(-1), Pane::Manifest);
        assert_eq!(Pane::Manifest.moved(1), Pane::Details);
        assert_eq!(Pane::Values.moved(1), Pane::Manifest);
    }

    #[test]
    fn a_release_is_found_by_its_name_and_namespace() {
        let releases = [release("a", "x"), release("web", "y"), release("web", "z")];
        let at =
            |name: &str, namespace: &str| position(&releases, &(namespace.into(), name.into()));
        assert_eq!(at("web", "z"), Some(2));
        assert_eq!(at("gone", "z"), None);
    }

    /// A tab that reads nothing, holding `releases` as if it had read them.
    pub(super) fn seeded(
        cx: &mut TestAppContext,
        t: &TestWorkspace,
        releases: Vec<HelmRelease>,
    ) -> Entity<HelmView> {
        let view = open_helm(cx, t);
        view.update(cx, |view, cx| {
            view._pinning = gpui_kit::Task::ready(());
            view._problem_updates = gpui_kit::Task::ready(());
            view.pin = None;
            view.list_task = None;
            view.releases = Load::Loading;
            view.list_loaded(Ok(listed(releases)), cx);
        });
        view
    }

    pub(super) fn listed(releases: Vec<HelmRelease>) -> HelmOutput {
        HelmOutput::Releases {
            releases: releases.into(),
            truncated: false,
            timed_out: false,
            stopped: false,
            limited: Vec::new(),
        }
    }

    fn rows(cx: &mut TestAppContext, view: &Entity<HelmView>) -> Vec<String> {
        view.read_with(cx, |view, _| view.row_labels())
    }

    // covers #1425: problems first and counted, a stuck release apart from a pending one, and a
    // count opens on a problem release.
    #[gpui_kit::test]
    async fn problem_releases_come_first_and_a_count_selects_one(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let view = seeded(
            cx,
            &t,
            vec![
                release_with("api", "deployed"),
                release_with("cron", "pending-upgrade"),
                release_with("db", "pending-install"),
                release_with("web", "failed"),
            ],
        );
        view.update(cx, |view, cx| {
            view.feed.problems = [helm_problem_of("db", HelmIssue::StuckPending)].into();
            view.feed.judged = true;
            view.select(0, cx);
        });
        assert_eq!(
            rows(cx, &view),
            [
                "web in demo, revision 2, failed",
                "db in demo, revision 2, pending-install, stuck",
                "api in demo, revision 2, deployed",
                "cron in demo, revision 2, pending-upgrade",
            ]
        );
        t.wait_for_element(cx, "helm-releases-view").await;
        assert_eq!(
            t.label(cx, "helm-count").as_deref(),
            Some("4 releases, 1 failed, 1 stuck")
        );
        assert_eq!(
            t.label(cx, ("helm-release", 0usize)).as_deref(),
            Some("web in demo, revision 2, failed")
        );

        cx.update_window(t.window, |_, window, cx| {
            view.update(cx, |view, cx| view.show_problems(window, cx));
        })
        .unwrap();
        assert_eq!(rows(cx, &view).len(), 2);
        view.read_with(cx, |view, _| assert_eq!(view.selected, Some(3)));
        assert_eq!(
            t.label(cx, "helm-pane-release").as_deref(),
            Some("demo/web")
        );

        t.click(cx, "helm-problems-only");
        assert_eq!(rows(cx, &view).len(), 4);
    }

    // A count's request holds for the list read after it: the cached one may not have the
    // problem yet.
    #[gpui_kit::test]
    async fn a_count_selects_a_problem_from_the_list_read_after_it(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let view = seeded(cx, &t, vec![release_with("api", "deployed")]);
        cx.update_window(t.window, |_, window, cx| {
            view.update(cx, |view, cx| view.show_problems(window, cx));
        })
        .unwrap();
        view.update(cx, |view, cx| {
            view.list_loaded(
                Ok(listed(vec![
                    release_with("api", "deployed"),
                    release_with("web", "failed"),
                ])),
                cx,
            );
            assert_eq!(view.selected, Some(1));
        });
        // The problem it selected then leaves the list: a new count picks an open one.
        cx.update_window(t.window, |_, window, cx| {
            view.update(cx, |view, cx| view.show_problems(window, cx));
        })
        .unwrap();
        view.update(cx, |view, cx| {
            view.list_loaded(Ok(listed(vec![release_with("db", "failed")])), cx);
            assert_eq!(view.selected, Some(0));
            // Without a count's request nothing takes a missing release's place.
            view.list_loaded(Ok(listed(vec![release_with("web", "failed")])), cx);
            assert_eq!(view.selected, None);
            assert!(view.missing().is_some());
        });
    }

    #[gpui_kit::test]
    async fn typing_filters_the_releases_and_escape_clears(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let view = seeded(
            cx,
            &t,
            vec![release_with("api", "deployed"), release("web", "payments")],
        );
        view.update(cx, |view, _| {
            view.content = Load::Ready(pane_lines(Pane::Values, yaml("a: 1")));
            view.pane = Pane::Values;
        });
        t.wait_for_element(cx, "helm-filter").await;
        // In Values, Esc in an input is also bound to closing Find.
        t.click(cx, "helm-filter");
        t.type_text(cx, "PAY");
        assert_eq!(rows(cx, &view), ["web in payments, revision 2, deployed"]);
        t.press(cx, "escape");
        assert_eq!(rows(cx, &view).len(), 2);
        t.type_text(cx, "nothing");
        assert!(t.find(cx, "helm-no-rows").is_some());
        t.press(cx, "escape");
        assert!(t.find(cx, "helm-no-rows").is_none());
        // Empty already: back to the releases.
        t.press(cx, "escape");
        cx.update_window(t.window, |_, window, cx| {
            assert!(view.read(cx).focus.is_focused(window));
        })
        .unwrap();
    }

    // covers #1426: the selected release leaving the list selects nothing and says so.
    #[gpui_kit::test]
    async fn a_selected_release_that_disappears_is_not_replaced(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let view = seeded(
            cx,
            &t,
            vec![
                release_with("api", "deployed"),
                release_with("web", "failed"),
            ],
        );
        view.update(cx, |view, cx| view.select_when_ready("demo", "web", cx));
        view.update(cx, |view, cx| {
            view.list_loaded(Ok(listed(vec![release_with("api", "deployed")])), cx);
            assert_eq!(view.selected, None);
            assert_eq!(view.view_state().release, None);
        });
        t.wait_for_element(cx, "helm-missing-release").await;
        assert_eq!(
            t.label(cx, "helm-missing-release").as_deref(),
            Some("Helm release demo/web is not in this list. It may have been uninstalled.")
        );
        assert!(t.find(cx, "helm-pane-release").is_none());

        // The last release gone: still said.
        view.update(cx, |view, cx| view.list_loaded(Ok(listed(Vec::new())), cx));
        assert!(t.find(cx, "helm-missing-release").is_some());

        view.update(cx, |view, cx| {
            view.list_loaded(Ok(listed(vec![release_with("api", "deployed")])), cx);
        });
        t.click(cx, ("helm-release", 0usize));
        assert!(t.find(cx, "helm-missing-release").is_none());
        view.read_with(cx, |view, _| assert_eq!(view.selected, Some(0)));
    }

    // The header names the revision read, not the older one the list shows.
    #[gpui_kit::test]
    async fn the_pane_names_the_revision_it_read(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let view = seeded(cx, &t, vec![release_with("web", "deployed")]);
        view.update(cx, |view, cx| {
            view.pane_loaded(Ok((Some(3), Lines::new("Status: deployed\n"))), cx);
        });
        t.wait_for_element(cx, "helm-pane-release").await;
        assert_eq!(
            t.label(cx, "helm-pane-release").as_deref(),
            Some("demo/web, revision 3, newer than the list's revision 2")
        );
    }

    // covers #1466: a revision stored after the list was read is named by the pane that shows it,
    // and the list is read again to catch up.
    #[gpui_kit::test]
    async fn a_revision_newer_than_the_list_is_named_and_listed(cx: &mut TestAppContext) {
        use crate::ui::support_tests::{WAIT, open_workspace_with};
        use flint_core::ConnectionState;
        use flint_e2e::fake_api::{CONTEXT, FakeApiServer, Gvr, Options, helm_release_secret};
        use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};

        cx.executor().allow_parking();
        let server = FakeApiServer::start_blocking(Options::default()).unwrap();
        let revision = |version: u64| {
            let record = json!({
                "name": "shop", "namespace": "demo", "version": version,
                "info": {"status": "deployed"}, "config": {"replicas": version},
            });
            server.set_object(
                &Gvr::core("secrets"),
                helm_release_secret("demo", "shop", version, "deployed", &record),
            );
        };
        revision(1);
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace_with(cx, dir.path(), |dir, _| {
            let path = dir.join("kubeconfig");
            server.write_kubeconfig(&path, Some("demo")).unwrap();
            vec![path]
        })
        .await;
        t.activate(cx, CONTEXT).await;
        t.wait_for_state(cx, CONTEXT, |s| matches!(s, ConnectionState::Connected(_)))
            .await;
        t.dispatch(
            cx,
            "workspace::ShowHelmReleases",
            json!({"cluster": CONTEXT, "namespace": "demo", "name": "shop"}),
        )
        .unwrap();
        let wait_for_header = async |cx: &mut TestAppContext, expected: &str| {
            cx.wait_for(t.window, WAIT, |window, _| {
                window
                    .try_find("helm-pane-release")
                    .is_some_and(|e| e.label() == Some(expected))
            })
            .await;
        };
        wait_for_header(cx, "demo/shop, revision 1").await;

        // No watch event tells of it: only the pane's read finds it.
        revision(2);
        t.dispatch(cx, "workspace::ShowHelmValues", json!(null))
            .unwrap();
        cx.wait_for(t.window, WAIT, |window, _| {
            (0usize..)
                .map_while(|i| window.try_find(("helm-release", i)))
                .any(|row| row.label() == Some("shop in demo, revision 2, deployed"))
        })
        .await;
        wait_for_header(cx, "demo/shop, revision 2").await;
        let view = t
            .workspace
            .read_with(cx, |ws, cx| ws.dock_view().read(cx).active_helm().cloned())
            .unwrap();
        let lines = view.read_with(cx, |view, _| view.view_state().lines);
        assert_eq!(lines, ["replicas: 2"]);
    }

    // While a pane is read again, its text may be behind its row: it says so until the answer.
    #[gpui_kit::test]
    async fn a_pane_says_that_it_is_being_read_again(cx: &mut TestAppContext) {
        use crate::ui::support_tests::{WAIT, open_workspace_with};
        use flint_core::ConnectionState;
        use flint_e2e::fake_api::{
            CONTEXT, FakeApiServer, Fault, Gvr, Options, Verb, helm_release_secret,
        };
        use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};

        cx.executor().allow_parking();
        let server = FakeApiServer::start_blocking(Options::default()).unwrap();
        let secrets = Gvr::core("secrets");
        let status = |status: &str| {
            let record = json!({
                "name": "shop", "namespace": "demo", "version": 1, "info": {"status": status},
            });
            let secret = helm_release_secret("demo", "shop", 1, status, &record);
            server.set_object(&secrets, secret);
        };
        status("pending-upgrade");
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace_with(cx, dir.path(), |dir, _| {
            let path = dir.join("kubeconfig");
            server.write_kubeconfig(&path, Some("demo")).unwrap();
            vec![path]
        })
        .await;
        t.activate(cx, CONTEXT).await;
        t.wait_for_state(cx, CONTEXT, |s| matches!(s, ConnectionState::Connected(_)))
            .await;
        t.dispatch(
            cx,
            "workspace::ShowHelmReleases",
            json!({"cluster": CONTEXT, "namespace": "demo", "name": "shop"}),
        )
        .unwrap();
        let wait_for = async |cx: &mut TestAppContext, id: &'static str, expected: &str| {
            cx.wait_for(t.window, WAIT, |window, _| {
                window
                    .try_find(id)
                    .is_some_and(|e| e.label() == Some(expected))
            })
            .await;
        };
        wait_for(cx, "helm-detail-status", "Status: pending-upgrade").await;

        status("deployed");
        let (hold, held) = Fault::hold();
        server.inject(hold.on(&secrets).verb(Verb::Get));
        t.dispatch(cx, "workspace::RefreshHelmReleases", json!({}))
            .unwrap();
        cx.wait_for(t.window, WAIT, |window, _| {
            (0usize..)
                .map_while(|i| window.try_find(("helm-release", i)))
                .any(|row| row.label() == Some("shop in demo, revision 1, deployed"))
        })
        .await;
        assert_eq!(
            t.label(cx, "helm-detail-status").as_deref(),
            Some("Status: pending-upgrade")
        );
        assert_eq!(
            t.label(cx, "helm-pane-release").as_deref(),
            Some("demo/shop, revision 1. Reading again…")
        );
        held.release();
        wait_for(cx, "helm-detail-status", "Status: deployed").await;
        wait_for(cx, "helm-pane-release", "demo/shop, revision 1").await;
    }

    // With as many matches as before, Find stays at the same one, however far it moved.
    #[gpui_kit::test]
    async fn find_keeps_its_number_while_the_matches_are_as_many(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let text = |above: usize| numbered(above) + &"needle\n".repeat(5);
        let view = show_text(cx, &t, Pane::Manifest, &text(100));
        t.press(cx, "secondary-f");
        t.type_text(cx, "needle");
        t.press_key_of(cx, "helm::NextMatchInHelm");
        for above in [150, 0, 100] {
            view.update(cx, |view, cx| {
                view.pane_loaded(Ok((Some(2), Lines::new(text(above)))), cx);
            });
            assert_eq!(
                t.label(cx, "helm-matches").as_deref(),
                Some("2 of 5"),
                "{above}"
            );
        }
    }

    // Text that goes or comes above, with a match more or less, leaves Find at the match nearest
    // the one it was at.
    #[gpui_kit::test]
    async fn find_stays_at_the_nearest_match_of_a_new_text(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        // `more` matches follow far below.
        let text = |above: usize, more: usize| {
            let far = numbered(100);
            let more = format!("{far}needle: 3\n").repeat(more);
            format!("{}needle: 1\n{far}needle: 2\n{more}", numbered(above))
        };
        let view = show_text(cx, &t, Pane::Manifest, &text(50, 0));
        t.press(cx, "secondary-f");
        t.type_text(cx, "needle");
        let read = |cx: &mut TestAppContext, above, more| {
            view.update(cx, |view, cx| {
                view.pane_loaded(Ok((Some(2), Lines::new(text(above, more)))), cx);
            });
            t.label(cx, "helm-matches")
        };
        assert_eq!(t.label(cx, "helm-matches").as_deref(), Some("1 of 2"));
        assert_eq!(read(cx, 40, 1).as_deref(), Some("1 of 3"), "removed above");
        assert_eq!(read(cx, 60, 0).as_deref(), Some("1 of 2"), "inserted above");
        t.press_key_of(cx, "helm::NextMatchInHelm");
        assert_eq!(read(cx, 50, 1).as_deref(), Some("2 of 3"), "removed above");
        assert_eq!(read(cx, 60, 0).as_deref(), Some("2 of 2"), "inserted above");
    }

    // The header of a pane that could not be read again keeps to one line, and the window's
    // state says the same.
    #[gpui_kit::test]
    async fn a_failed_reread_is_one_line_and_in_the_state(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let view = seeded(cx, &t, vec![release_with("web", "deployed")]);
        cx.simulate_window_resize(
            t.window,
            gpui_kit::size(gpui_kit::px(700.), gpui_kit::px(500.)),
        );
        let height = |cx: &mut TestAppContext| {
            let header = t.find(cx, "helm-pane-release").unwrap();
            header.bounds().size.height
        };
        view.update(cx, |view, cx| {
            view.pane_loaded(Ok((Some(2), Lines::new("Status: deployed\n"))), cx);
        });
        let one_line = height(cx);
        view.update(cx, |view, cx| {
            view.pane_loaded(Err(HelmError::Forbidden), cx);
        });
        assert_eq!(height(cx), one_line);
        let header = t.label(cx, "helm-pane-release").unwrap();
        assert!(
            header.ends_with(&HelmError::Forbidden.to_string()),
            "{header}"
        );
        let state = view.read_with(cx, |view, _| view.view_state());
        assert_eq!(state.header, Some(header));
    }

    // covers UP-72: a page keeps a line of the one before at any height of the dock.
    #[gpui_kit::test]
    async fn paging_skips_nothing_at_the_least_and_most_dock_height(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        for pane in [Pane::Details, Pane::Manifest] {
            for height in [1., 10_000.] {
                let view = seeded(cx, &t, vec![release_with("web", "deployed")]);
                view.update(cx, |view, cx| {
                    view.pane = pane;
                    let text = format!("Status: deployed\nDescription: x\n{}", numbered(200));
                    view.pane_loaded(Ok((Some(2), Lines::new(text))), cx);
                });
                t.dispatch(cx, "workspace::SetDockHeight", json!({"height": height}))
                    .unwrap();
                let focus = view.read_with(cx, |view, _| view.focus.clone());
                cx.update_window(t.window, |_, window, cx| window.focus(&focus, cx))
                    .unwrap();
                let place = |cx: &mut TestAppContext| {
                    assert!(t.find(cx, "helm-releases-view").is_some());
                    view.read_with(cx, |view, _| {
                        let scroll = match pane {
                            Pane::Details => view.details_scroll.clone(),
                            _ => view.pane_scroll.0.borrow().base_handle.clone(),
                        };
                        let shown = f32::from(scroll.bounds().size.height);
                        let max = f32::from(scroll.max_offset().y);
                        (f32::from(-scroll.offset().y), shown, max)
                    })
                };
                let (mut top, shown, max) = place(cx);
                assert!(max > 0., "{pane:?} at {height}: nothing to scroll");
                let line = super::LINE_HEIGHT;
                while top < max {
                    t.press(cx, "pagedown");
                    let (next, ..) = place(cx);
                    let step = next - top;
                    assert!(step > 0., "{pane:?} at {height}: stuck at {top}");
                    let most = match pane {
                        // Never past what was on screen, however little.
                        Pane::Details => (shown - line).max(super::DETAILS_LINE).min(shown),
                        // With no room for two lines it still goes on, a line at a time.
                        _ => (shown - line).max(line),
                    };
                    assert!(
                        step <= most + 0.1,
                        "{pane:?} at {height}: {step} of {shown}"
                    );
                    top = next;
                }
            }
        }
    }

    fn numbered(lines: usize) -> String {
        (0..lines).map(|n| format!("line: {n}\n")).collect()
    }

    // covers #1466: another release's problem reads the list again, and the reader stays where
    // they are, with their Find, whatever that read brings.
    #[gpui_kit::test]
    async fn a_list_read_again_keeps_the_pane_and_its_place(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let view = show_text(cx, &t, Pane::Manifest, &numbered(200));
        view.update(cx, |view, _| view.read_revision = Some(2));
        t.press(cx, "secondary-f");
        t.type_text(cx, "line: 150");
        assert_eq!(t.label(cx, "helm-matches").as_deref(), Some("1 of 1"));
        let place = view.read_with(cx, |view, _| whole_lines(view));
        assert!(place.0 > 100, "{place:?}");
        let header = |cx: &mut TestAppContext| t.label(cx, "helm-pane-release").unwrap();
        let first_line = |cx: &mut TestAppContext| {
            view.read_with(cx, |view, _| view.view_state().lines[0].clone())
        };

        let same = listed(vec![release_with("web", "deployed")]);
        view.update(cx, |view, cx| view.list_loaded(Ok(same), cx));
        assert_eq!(header(cx), "demo/web, revision 2");
        assert_eq!(first_line(cx), "line: 0");
        assert_eq!(view.read_with(cx, |view, _| whole_lines(view)), place);
        assert_eq!(t.label(cx, "helm-matches").as_deref(), Some("1 of 1"));

        // A new revision: the old text stays, named, until the new one is in.
        let mut next = release_with("web", "deployed");
        next.revision = 3;
        view.update(cx, |view, cx| view.list_loaded(Ok(listed(vec![next])), cx));
        assert_eq!(
            header(cx),
            "demo/web, revision 2, older than the list's revision 3"
        );
        assert_eq!(first_line(cx), "line: 0");

        view.update(cx, |view, cx| {
            view.pane_loaded(Err(HelmError::TimedOut), cx);
        });
        assert_eq!(first_line(cx), "line: 0");
        assert_eq!(
            header(cx),
            "demo/web, revision 2, older than the list's revision 3. Could not read it again: \
             The cluster did not answer in time."
        );

        view.update(cx, |view, cx| {
            let text = format!("new: 1\n{}", numbered(200));
            view.pane_loaded(Ok((Some(3), Lines::new(text))), cx);
        });
        assert_eq!(header(cx), "demo/web, revision 3");
        assert_eq!(first_line(cx), "new: 1");
        assert_eq!(view.read_with(cx, |view, _| whole_lines(view)), place);
        assert_eq!(t.label(cx, "helm-matches").as_deref(), Some("1 of 1"));
        // The match is a line further down, and Find knows.
        view.read_with(cx, |view, _| {
            let Load::Ready(lines) = &view.content else {
                panic!("no content");
            };
            let found = view.find.as_ref().unwrap().matcher.matched_ranges()[0].start;
            assert_eq!(found, lines.starts[151] as usize);
        });
    }

    // covers #1466: a list that never shows the newer revision is not read for it for ever.
    #[gpui_kit::test]
    async fn the_list_is_read_once_for_a_newer_revision(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let view = seeded(cx, &t, vec![release_with("web", "deployed")]);
        view.update(cx, |view, cx| {
            // Any pin will do: what it reads is not waited for.
            view.pin = Some(Err(HelmError::Stopped));
            let mut read = |revision| {
                view.refreshing = false;
                view.pane_loaded(Ok((Some(revision), Lines::new("a: 1"))), cx);
                view.refreshing
            };
            assert!(!read(2));
            assert!(read(3));
            // That read failed: the next pane read asks for it again.
            view.list_loaded(Err(HelmError::TimedOut), cx);
            let mut read = |view: &mut HelmView, revision| {
                view.refreshing = false;
                view.pane_loaded(Ok((Some(revision), Lines::new("a: 1"))), cx);
                view.refreshing
            };
            assert!(read(view, 3), "asked again after a failure");
            view.list_task = None;
        });
        view.update(cx, |view, cx| {
            // This one is in, and shows revision 2 still.
            view.list_loaded(Ok(listed(vec![release_with("web", "deployed")])), cx);
            let mut read = |revision| {
                view.refreshing = false;
                view.pane_loaded(Ok((Some(revision), Lines::new("a: 1"))), cx);
                view.refreshing
            };
            assert!(!read(3));
            assert!(read(4));
            view.list_task = None;
        });
    }

    // covers #1466: a page goes on from what is on screen, a line of it kept.
    #[gpui_kit::test]
    async fn paging_shows_every_line_from_where_the_pane_is(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let view = show_text(cx, &t, Pane::Manifest, &numbered(120));
        let place = |cx: &mut TestAppContext| {
            assert!(t.find(cx, "helm-releases-view").is_some());
            view.read_with(cx, |view, _| whole_lines(view))
        };
        let (first, mut last) = place(cx);
        assert_eq!(first, 0);
        assert!(last < 20, "the default dock shows {last} lines");
        let mut pages = 0;
        while last < 119 {
            t.press(cx, "pagedown");
            let (top, bottom) = place(cx);
            assert!(
                top <= last && bottom > last,
                "{top}..={bottom} after {last}"
            );
            last = bottom;
            pages += 1;
            assert!(pages < 100);
        }

        // As the mouse leaves it.
        view.update(cx, |view, cx| {
            let scroll = view.pane_scroll.0.borrow().base_handle.clone();
            scroll.set_offset(gpui_kit::point(gpui_kit::px(0.), gpui_kit::px(-900.)));
            cx.notify();
        });
        assert_eq!(place(cx).0, 50);
        let (_, last) = place(cx);
        t.press(cx, "pagedown");
        assert_eq!(place(cx).0, last);
        t.press(cx, "pageup");
        assert_eq!(place(cx).0, 50);
    }

    // Only a whole list, read now, says a release may be uninstalled.
    #[gpui_kit::test]
    async fn an_incomplete_list_does_not_say_a_release_is_gone(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let view = seeded(cx, &t, vec![release_with("web", "deployed")]);
        view.update(cx, |view, cx| {
            view.list_loaded(
                Ok(HelmOutput::Releases {
                    releases: [release_with("api", "deployed")].into(),
                    truncated: true,
                    timed_out: false,
                    stopped: false,
                    limited: Vec::new(),
                }),
                cx,
            );
            assert_eq!(
                view.missing().as_deref(),
                Some("Helm release demo/web is not in this list, which is incomplete.")
            );
        });
    }

    // A count opens on an open problem of the list read: not on a suppressed one it held, and
    // not on a release that has left while another failed.
    #[gpui_kit::test]
    async fn a_count_selects_an_open_problem(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let view = seeded(
            cx,
            &t,
            vec![release_with("api", "failed"), release_with("web", "failed")],
        );
        view.update(cx, |view, cx| {
            view.feed.suppressed = [("demo".into(), "api".into())].into();
            view.select(0, cx);
        });
        cx.update_window(t.window, |_, window, cx| {
            view.update(cx, |view, cx| view.show_problems(window, cx));
        })
        .unwrap();
        view.read_with(cx, |view, _| assert_eq!(view.selected, Some(1)));

        cx.update_window(t.window, |_, window, cx| {
            view.update(cx, |view, cx| view.show_problems(window, cx));
        })
        .unwrap();
        view.update(cx, |view, cx| {
            view.list_loaded(Ok(listed(vec![release_with("db", "failed")])), cx);
            assert_eq!(view.selected, Some(0));
            assert!(view.missing().is_none());
        });
    }

    // A release asked for by name is shown, whatever hid it.
    #[gpui_kit::test]
    async fn a_release_asked_for_is_not_left_hidden(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let view = seeded(
            cx,
            &t,
            vec![
                release_with("api", "deployed"),
                release_with("web", "failed"),
            ],
        );
        t.wait_for_element(cx, "helm-filter").await;
        t.click(cx, "helm-problems-only");
        t.click(cx, "helm-filter");
        t.type_text(cx, "web");
        view.update(cx, |view, cx| view.select_when_ready("demo", "api", cx));
        cx.run_until_parked();
        assert_eq!(rows(cx, &view).len(), 2);
        t.find(cx, "helm-filter");
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            let (input, _) = view.filter_input.as_ref().unwrap();
            assert_eq!(input.read(cx).value(), "");
            assert!(!view.problems_only);
        });

        // Also when only the list read later holds it.
        t.click(cx, "helm-problems-only");
        view.update(cx, |view, cx| {
            view.select_when_ready("demo", "db", cx);
            view.list_loaded(
                Ok(listed(vec![
                    release_with("db", "deployed"),
                    release_with("web", "failed"),
                ])),
                cx,
            );
            assert_eq!(view.selected, Some(0));
            assert!(!view.problems_only);
        });
    }

    // How long a release has failed is said only beside the revision it was said of.
    // The command for the rest of a reason names this cluster's context, and copies.
    #[gpui_kit::test]
    async fn the_history_command_names_the_context_and_copies(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let view = seeded(cx, &t, vec![release_with("web", "failed")]);
        view.update(cx, |view, cx| {
            let lines =
                Lines::new("Status: failed\nDescription: Failed: x\n  Helm stored more text.\n");
            view.pane_loaded(Ok((Some(2), lines)), cx);
        });
        let command = "helm history web -n demo --kube-context kind-beta";
        t.wait_for_element(cx, "helm-detail-more").await;
        assert_eq!(
            t.label(cx, "helm-detail-more"),
            Some(format!("Helm stored more text. Read it with: {command}"))
        );
        t.click(cx, "helm-copy-command");
        assert_eq!(
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some(command)
        );
    }

    #[gpui_kit::test]
    async fn a_list_that_empties_gives_focus_back_from_the_filter(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let view = seeded(cx, &t, vec![release_with("web", "deployed")]);
        t.wait_for_element(cx, "helm-filter").await;
        t.click(cx, "helm-filter");
        view.update(cx, |view, cx| view.list_loaded(Ok(listed(Vec::new())), cx));
        t.wait_for_element(cx, "helm-empty").await;
        let focus = view.read_with(cx, |view, _| view.focus.clone());
        cx.update_window(t.window, |_, window, _| {
            assert!(focus.is_focused(window));
        })
        .unwrap();
    }

    // An upgrade completes on the same revision: what the list said of it as pending is not
    // said beside "deployed".
    #[gpui_kit::test]
    async fn a_changed_status_carries_no_older_problem(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let view = seeded(cx, &t, vec![release_with("web", "pending-upgrade")]);
        let read = |cx: &mut TestAppContext, status: &str| {
            view.update(cx, |view, cx| {
                let mut problem = helm_problem_of("web", HelmIssue::StuckPending);
                problem.since = Some(jiff::Timestamp::UNIX_EPOCH);
                view.feed.problems = [problem].into();
                let lines = Lines::new(format!("Status: {status}\nDescription: x\n"));
                view.pane_loaded(Ok((Some(2), lines)), cx);
            });
        };
        read(cx, "pending-upgrade");
        t.wait_for_element(cx, ("helm-detail-problem", 0usize))
            .await;
        read(cx, "deployed");
        assert!(t.find(cx, ("helm-detail-problem", 0usize)).is_none());
    }

    #[gpui_kit::test]
    async fn a_release_in_a_config_map_is_read_with_that_driver(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let view = seeded(cx, &t, vec![release_with("web", "failed")]);
        let details = HelmDetails {
            name: "web".into(),
            namespace: "demo".into(),
            status: "failed".into(),
            more_stored: true,
            in_config_map: true,
            ..HelmDetails::default()
        };
        view.update(cx, |view, cx| {
            let lines = pane_lines(Pane::Details, HelmOutput::Details(details.into()));
            view.pane_loaded(Ok((Some(2), lines)), cx);
            assert_eq!(
                view.more_command().as_deref(),
                Some("HELM_DRIVER=configmap helm history web -n demo --kube-context kind-beta")
            );
        });
    }

    #[gpui_kit::test]
    async fn a_newer_revision_read_carries_no_older_problem(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let view = seeded(cx, &t, vec![release_with("web", "failed")]);
        let read = |cx: &mut TestAppContext, revision| {
            view.update(cx, |view, cx| {
                let mut problem = helm_problem_of("web", HelmIssue::Failed);
                problem.since = Some(jiff::Timestamp::UNIX_EPOCH);
                view.feed.problems = [problem].into();
                let lines = Lines::new("Status: failed\nDescription: Failed: x\n");
                view.pane_loaded(Ok((Some(revision), lines)), cx);
            });
        };
        read(cx, 2);
        t.wait_for_element(cx, ("helm-detail-problem", 0usize))
            .await;
        read(cx, 3);
        assert!(t.find(cx, ("helm-detail-problem", 0usize)).is_none());
    }

    #[gpui_kit::test]
    async fn slash_leaves_focus_where_no_filter_is_drawn(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let view = seeded(cx, &t, Vec::new());
        t.wait_for_element(cx, "helm-empty").await;
        let focus = view.read_with(cx, |view, _| view.focus.clone());
        cx.update_window(t.window, |_, window, cx| window.focus(&focus, cx))
            .unwrap();
        t.press(cx, "/");
        cx.update_window(t.window, |_, window, _| {
            assert!(focus.is_focused(window));
        })
        .unwrap();
    }

    // The read stopping early and the list being cut are said apart, and an empty list names
    // what was read.
    #[gpui_kit::test]
    async fn an_incomplete_list_says_what_left_it_so(cx: &mut TestAppContext) {
        use flint_core::helm::{Driver, LimitedView, MAX_ROWS};
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let view = seeded(cx, &t, Vec::new());
        let list = |count: usize, stopped, limited: Vec<LimitedView>| HelmOutput::Releases {
            releases: (0..count)
                .map(|n| release(&format!("app-{n}"), "demo"))
                .collect(),
            truncated: stopped || count >= MAX_ROWS,
            timed_out: false,
            stopped,
            limited,
        };
        let note = |cx: &mut TestAppContext, output: HelmOutput| {
            view.update(cx, |view, cx| {
                view.list_loaded(Ok(output), cx);
                view.limited.clone()
            })
        };
        assert_eq!(
            note(cx, list(1, true, Vec::new())).as_deref(),
            Some(super::STOPPED_NOTE)
        );
        assert_eq!(
            note(cx, list(MAX_ROWS, false, Vec::new())).as_deref(),
            Some(super::CUT_NOTE)
        );
        assert_eq!(
            note(cx, list(MAX_ROWS, true, Vec::new())),
            Some(format!(
                "{} {}",
                super::STOPPED_NOTE,
                super::CUT_OF_READ_NOTE
            ))
        );

        let secrets = LimitedView {
            driver: Driver::Secrets,
            read: vec!["demo".to_owned(), "shop".to_owned()],
            unread: 3,
            unanswered: 0,
        };
        note(cx, list(0, false, vec![secrets]));
        t.wait_for_element(cx, "helm-empty").await;
        assert_eq!(
            t.label(cx, "helm-empty").as_deref(),
            Some(
                "No Helm releases found in what was read: Secrets in demo, shop; ConfigMaps \
                 across the cluster."
            )
        );
        note(cx, list(0, false, Vec::new()));
        assert_eq!(t.label(cx, "helm-empty").as_deref(), Some(super::EMPTY));
    }

    #[gpui_kit::test]
    async fn an_empty_problems_list_says_that_healthy_ones_match(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let _view = seeded(cx, &t, vec![release_with("api", "deployed")]);
        t.wait_for_element(cx, "helm-filter").await;
        t.click(cx, "helm-problems-only");
        t.click(cx, "helm-filter");
        t.type_text(cx, "api");
        assert_eq!(
            t.label(cx, "helm-no-rows").as_deref(),
            Some(super::NO_MATCHING_PROBLEMS)
        );
    }

    // covers #1425: the filter is reached and left from the keyboard, as a resource list's.
    #[gpui_kit::test]
    async fn the_filter_keys_match_the_resource_list(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let releases = (0..100)
            .map(|n| release_with(&format!("app-{n:03}"), "deployed"))
            .collect();
        let view = seeded(cx, &t, releases);
        t.wait_for_element(cx, "helm-filter").await;
        let focus = view.read_with(cx, |view, _| view.focus.clone());
        cx.update_window(t.window, |_, window, cx| window.focus(&focus, cx))
            .unwrap();
        let on_rows = |cx: &mut TestAppContext| {
            cx.update_window(t.window, |_, window, _| focus.is_focused(window))
                .unwrap()
        };
        view.update(cx, |view, cx| view.select(80, cx));

        t.press(cx, "/");
        assert!(!on_rows(cx));
        t.type_text(cx, "app-00");
        t.press(cx, "enter");
        assert!(on_rows(cx));
        assert_eq!(rows(cx, &view).len(), 10);
        view.read_with(cx, |view, _| assert_eq!(view.selected, Some(80)));

        // Down selects the first shown, since the selection is not among them.
        t.press(cx, "/");
        t.press(cx, "down");
        assert!(on_rows(cx));
        view.read_with(cx, |view, _| assert_eq!(view.selected, Some(0)));

        // Clearing keeps the selection in view rather than jumping to the top.
        view.update(cx, |view, cx| view.select(9, cx));
        view.update(cx, |view, cx| view.select(80, cx));
        t.press(cx, "/");
        t.press(cx, "escape");
        t.find(cx, "helm-releases-view");
        assert!(t.find(cx, ("helm-release", 80usize)).is_some());
    }

    // The widest line as drawn sizes the sideways scroll, and Find scrolls to its match.
    #[gpui_kit::test]
    async fn long_lines_are_measured_as_drawn(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let text = format!("{}\n{}needle\n", "é".repeat(400), "x".repeat(600));
        let view = show_text(cx, &t, Pane::Manifest, &text);
        t.wait_for_element(cx, "helm-releases-view").await;
        t.find(cx, "helm-releases-view");
        view.read_with(cx, |view, _| {
            let Load::Ready(lines) = &view.content else {
                panic!("no content");
            };
            assert_eq!(lines.widest.get(), Some(&1));
        });
        t.press(cx, "secondary-f");
        t.type_text(cx, "needle");
        t.find(cx, "helm-releases-view");
        view.read_with(cx, |view, _| {
            let scroll = view.pane_scroll.0.borrow().base_handle.clone();
            let (at, max) = (-scroll.offset().x, scroll.max_offset().x);
            assert!(at > max * 0.75, "{at:?} of {max:?}");
        });
    }

    // covers #1424: one long word with nowhere to break wraps too, in a narrow window.
    #[gpui_kit::test]
    async fn an_unbroken_reason_wraps_in_a_narrow_pane(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let view = seeded(cx, &t, vec![release_with("web", "failed")]);
        let details = HelmDetails {
            status: "failed".into(),
            description: "x".repeat(300),
            ..HelmDetails::default()
        };
        view.update(cx, |view, cx| {
            let lines = pane_lines(Pane::Details, HelmOutput::Details(details.into()));
            view.pane_loaded(Ok((None, lines)), cx);
        });
        cx.simulate_window_resize(
            t.window,
            gpui_kit::size(gpui_kit::px(700.), gpui_kit::px(500.)),
        );
        t.wait_for_element(cx, "helm-detail-reason").await;
        let status = t.find(cx, "helm-detail-status").unwrap().bounds();
        let reason = t.find(cx, "helm-detail-reason").unwrap().bounds();
        let pane = t.find(cx, "helm-details").unwrap().bounds();
        assert!(reason.size.height > status.size.height * 2., "{reason:?}");
        assert!(reason.right() <= pane.right(), "{reason:?} {pane:?}");
    }

    // A context pointed at another server: its problems say nothing of the releases listed.
    #[gpui_kit::test]
    async fn another_servers_problems_do_not_mark_the_old_list(cx: &mut TestAppContext) {
        use crate::ui::support_tests::{WAIT, open_workspace_with};
        use flint_core::ConnectionState;
        use flint_e2e::fake_api::{CONTEXT, FakeApiServer, Gvr, Options, helm_release_secret};
        use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};

        cx.executor().allow_parking();
        let serve = |status: &str| {
            let server = FakeApiServer::start_blocking(Options::default()).unwrap();
            let record = json!({
                "name": "shop", "namespace": "demo", "version": 1,
                "info": {"status": status},
            });
            server.set_object(
                &Gvr::core("secrets"),
                helm_release_secret("demo", "shop", 1, status, &record),
            );
            server
        };
        let (first, second) = (serve("deployed"), serve("failed"));
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("kubeconfig");
        let path = file.clone();
        let t = open_workspace_with(cx, dir.path(), |_, _| {
            first.write_kubeconfig(&path, Some("demo")).unwrap();
            vec![path.clone()]
        })
        .await;
        t.activate(cx, CONTEXT).await;
        t.wait_for_state(cx, CONTEXT, |s| matches!(s, ConnectionState::Connected(_)))
            .await;
        t.dispatch(
            cx,
            "workspace::ShowHelmReleases",
            json!({"cluster": CONTEXT}),
        )
        .unwrap();
        cx.wait_for(t.window, WAIT, |window, _| {
            (0usize..)
                .map_while(|i| window.try_find(("helm-release", i)))
                .any(|row| row.label() == Some("shop in demo, revision 1, deployed"))
        })
        .await;
        let view = t
            .workspace
            .read_with(cx, |ws, cx| ws.dock_view().read(cx).active_helm().cloned())
            .unwrap();

        second.write_kubeconfig(&file, Some("demo")).unwrap();
        let core = t.model.read_with(cx, |model, _| model.core().clone());
        core.reload_kubeconfig().await.unwrap();
        t.activate(cx, CONTEXT).await;
        cx.wait_for(t.window, WAIT, |_, _| {
            core.telemetry(CONTEXT).is_some_and(|telemetry| {
                super::marks::helm_problems(&telemetry.snapshot.problems)
                    .next()
                    .is_some()
            })
        })
        .await;
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(view.feed.problems.is_empty(), "{:?}", view.feed.problems);
        });
    }

    // covers #1424: the status and the whole reason come first and wrap.
    #[gpui_kit::test]
    async fn a_long_failure_reason_wraps_below_the_status(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let view = seeded(cx, &t, vec![release_with("web", "failed")]);
        let reason = format!(
            "Failed: {}end (some values masked)",
            "timed out ".repeat(30)
        );
        let details = HelmDetails {
            status: "failed".into(),
            description: reason.clone(),
            ..HelmDetails::default()
        };
        view.update(cx, |view, cx| {
            view.content = Load::Ready(pane_lines(
                Pane::Details,
                HelmOutput::Details(details.into()),
            ));
            cx.notify();
        });
        t.wait_for_element(cx, "helm-detail-reason").await;
        let status = t.find(cx, "helm-detail-status").unwrap().bounds();
        let shown = t.find(cx, "helm-detail-reason").unwrap();
        assert_eq!(shown.label(), Some(reason.as_str()));
        let pane = t.find(cx, "helm-details").unwrap().bounds();
        let shown = shown.bounds();
        assert!(shown.size.height > status.size.height * 2., "{shown:?}");
        assert!(shown.right() <= pane.right(), "{shown:?} {pane:?}");
        assert!(status.top() < shown.top());
    }

    // covers #1424: a long line's end is reached from the keyboard.
    #[gpui_kit::test]
    async fn shift_arrows_scroll_to_the_end_of_a_long_line(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let text = format!("short: 1\nlong: {}end\n", "x".repeat(600));
        let view = show_text(cx, &t, Pane::Manifest, &text);
        t.wait_for_element(cx, "helm-releases-view").await;
        assert!(t.find(cx, "helm-mask-note").is_some());
        let offset = |cx: &mut TestAppContext| {
            view.read_with(cx, |view, _| {
                let scroll = view.pane_scroll.0.borrow().base_handle.clone();
                (scroll.offset().x, scroll.max_offset().x)
            })
        };
        let (start, max) = offset(cx);
        assert!(max > gpui_kit::px(0.), "nothing to scroll: {max:?}");
        for _ in 0..100 {
            t.press(cx, "shift-right");
            t.find(cx, "helm-releases-view");
        }
        let (end, max) = offset(cx);
        assert_eq!(end, -max);
        assert!(end < start);
        t.press(cx, "shift-left");
        assert!(offset(cx).0 > end);
    }

    #[test]
    fn cluster_text_cannot_break_a_row() {
        let label = release_label(&release("we\nb", "ns\u{1b}[2J"));
        assert!(
            !label.contains('\n') && !label.contains('\u{1b}'),
            "{label}"
        );
        let text = history_text(&[HelmRevision {
            revision: 3,
            updated: "t".into(),
            status: "failed".into(),
            chart: "c".into(),
            description: "line\nbreak".into(),
        }]);
        assert_eq!(text.lines().count(), 1, "{text}");
    }

    #[test]
    fn empty_values_say_so() {
        let lines = pane_lines(Pane::Values, yaml(""));
        assert_eq!(lines.line(0), NO_VALUES);
    }

    #[test]
    fn details_read_as_labelled_lines() {
        let text = details_text(&HelmDetails {
            name: "web".into(),
            revision: 4,
            chart: "web".into(),
            chart_version: "1.2.3".into(),
            ..HelmDetails::default()
        });
        assert!(text.contains("Revision: 4\n"), "{text}");
        assert!(text.contains("Chart: web-1.2.3\n"), "{text}");
    }
}
