//! A cluster's Helm releases (ADR-0004), read-only, in a dock tab: the list on the left, and the
//! selected release's details, history, masked values or manifest on the right. Every read goes
//! through the core, which reads Helm's records with the cluster's read client, held to the
//! definition this tab opened on. Closing the tab or moving the selection drops the read in
//! flight, which ends it.

use std::ops::Range;
use std::sync::Arc;

use flint_core::ClusterId;
use flint_core::handle::CoreHandle;
use flint_core::helm::{
    HelmDetails, HelmError, HelmOutput, HelmPin, HelmQuery, HelmRelease, HelmRevision, MAX_ROWS,
    ReleaseRef,
};
use flint_core::problems::{Problem, ProblemSubject};
use flint_core::telemetry::{KindCheck, WatchedKind};
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Selectable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::dock::{DockItem, TabKey, TabStatus};
use super::registry::{
    self, RefreshHelmReleases, SelectFirst, SelectHelmRelease, SelectLast, SelectNext, SelectPrev,
    ShowHelmDetails, ShowHelmHistory, ShowHelmManifest, ShowHelmValues,
};

const ROW_HEIGHT: f32 = 24.;
const LINE_HEIGHT: f32 = 18.;
/// Lines of a pane the automation state carries: every state read copies them.
#[cfg(any(test, feature = "automation"))]
const STATE_MAX_LINES: usize = 2000;
const PANE_LOADING: &str = "Loading…";
/// Lines moved by Page Up and Page Down.
const PAGE: usize = 20;
pub const EMPTY: &str = "No Helm releases on this cluster.";
/// Above a list the read ran out of time for.
pub const TIMED_OUT_NOTE: &str = "The cluster did not answer in time, so this list is \
                                  incomplete: releases may be missing, and a row may not be its \
                                  release's newest revision.";
pub const NO_VALUES: &str = "This release has no user-supplied values.";
/// Ends a history that leaves revisions out.
pub const HISTORY_INCOMPLETE: &str =
    "History incomplete: this release stores more revisions than Flint reads.\n";
pub const MASK_NOTE: &str = "Secrets are masked by pattern, so one in an unusual format can get \
                             through. Chart notes are not shown.";

/// Shown when a specifically requested Helm release is not present in the loaded list.
pub fn missing_release_note(namespace: &str, name: &str) -> String {
    format!(
        "Helm release {}/{} was not found on this cluster.",
        one_line(namespace),
        one_line(name)
    )
}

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
        Self { text, starts }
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
    [
        ("Name", d.name.as_str()),
        ("Namespace", d.namespace.as_str()),
        ("Revision", &d.revision.to_string()),
        ("Status", d.status.as_str()),
        ("Chart", chart.as_str()),
        ("App version", d.app_version.as_str()),
        ("First deployed", d.first_deployed.as_str()),
        ("Last deployed", d.last_deployed.as_str()),
        ("Description", d.description.as_str()),
    ]
    .iter()
    .map(|(label, value)| format!("{label}: {}\n", one_line(value)))
    .collect()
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
fn one_line(text: &str) -> String {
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
        HelmOutput::Text(text) if text.is_empty() && pane == Pane::Values => Lines::new(NO_VALUES),
        HelmOutput::Text(text) => Lines::new(text),
        HelmOutput::Releases { .. } => Lines::new(""),
    }
}

/// The row to select in `releases`: the one selected before if it is still there.
pub fn keep_selection(releases: &[HelmRelease], previous: Option<(&str, &str)>) -> Option<usize> {
    if releases.is_empty() {
        return None;
    }
    let kept = previous.and_then(|(name, namespace)| {
        releases
            .iter()
            .position(|r| r.name == name && r.namespace == namespace)
    });
    Some(kept.unwrap_or(0))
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

/// The colour a release's status reads in: red when failed, amber while something is under way.
fn status_color(status: &str, theme: &gpui_kit::component::Theme) -> Hsla {
    match status {
        "deployed" | "superseded" | "uninstalled" => theme.muted_foreground,
        "failed" => theme.danger,
        _ => theme.warning,
    }
}

/// A time of day in the local zone, with the date when it is not today.
fn read_clock(at: jiff::Timestamp) -> String {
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

pub struct HelmView {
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
    /// Why the latest read failed while `releases` still holds the one before it.
    read_error: Option<HelmError>,
    /// A read of the list is in flight.
    refreshing: bool,
    truncated: bool,
    selected: Option<usize>,
    /// The selected release's name and namespace, kept across a refresh.
    last_selected: Option<(String, String)>,
    /// A release (namespace, name) to select once the list holds it, as a problem asks for.
    wanted: Option<(String, String)>,
    /// A requested release (namespace, name) that was not found when the list loaded.
    missing_release: Option<(String, String)>,
    pane: Pane,
    content: Load<Lines>,
    list_scroll: UniformListScrollHandle,
    pane_scroll: UniformListScrollHandle,
    pane_line: usize,
    /// Dropped to end the run in flight.
    list_task: Option<Task<()>>,
    pane_task: Option<Task<()>>,
}

fn helm_problems(problems: &[Problem]) -> impl Iterator<Item = &Problem> {
    problems
        .iter()
        .filter(|p| matches!(p.id.subject, ProblemSubject::HelmRelease { .. }))
}

fn helm_problems_changed(previous: &mut Arc<[Problem]>, current: Option<Arc<[Problem]>>) -> bool {
    // Keep the last known problems across gaps in the Helm watch.
    let Some(current) = current else {
        return false;
    };
    // The wake-up is shared by all clusters and all kinds of telemetry.
    if Arc::ptr_eq(previous, &current) {
        return false;
    }
    let changed = helm_problems(previous).ne(helm_problems(&current));
    *previous = current;
    changed
}

impl HelmView {
    pub fn new(core: CoreHandle, cluster: ClusterId, cx: &mut Context<Self>) -> Self {
        // Asked here, not in the task, so the pin is of the definition the tab opened on.
        let pinning = core.helm_pin(&cluster);
        let _pinning = cx.spawn(async move |this, cx| {
            let pin = pinning.await;
            let _ = this.update(cx, |view, cx| {
                view.pin = Some(pin);
                view.refresh(cx);
            });
        });
        // Subscribe before taking the baseline so a change during the first read isn't lost.
        let mut updates = core.telemetry_updates();
        let problems = {
            let core = core.clone();
            let cluster = cluster.clone();
            move || {
                core.telemetry(&cluster)
                    .filter(|t| t.snapshot.kind(WatchedKind::HelmSecrets) == &KindCheck::Current)
                    .map(|t| t.snapshot.problems.clone())
            }
        };
        let mut previous = problems().unwrap_or_default();
        let _problem_updates = cx.spawn(async move |this, cx| {
            while updates.changed().await {
                if helm_problems_changed(&mut previous, problems())
                    && this.update(cx, Self::refresh).is_err()
                {
                    break;
                }
            }
        });
        Self {
            core,
            cluster,
            pin: None,
            _pinning,
            _problem_updates,
            limited: None,
            focus: cx.focus_handle(),
            releases: Load::Loading,
            read_at: None,
            read_error: None,
            refreshing: false,
            truncated: false,
            selected: None,
            last_selected: None,
            wanted: None,
            missing_release: None,
            pane: Pane::Details,
            content: Load::Loading,
            list_scroll: UniformListScrollHandle::new(),
            pane_scroll: UniformListScrollHandle::new(),
            pane_line: 0,
            list_task: None,
            pane_task: None,
        }
    }

    /// How the tab is doing, as the window's state reports it.
    #[cfg(any(test, feature = "automation"))]
    pub fn status_state(&self) -> (super::view_state::TabStatusState, String) {
        use super::view_state::TabStatusState as S;
        match &self.releases {
            Load::Loading => (S::Connecting, "Loading…".to_owned()),
            Load::Ready(_) if self.refreshing => (S::Connecting, "Reading…".to_owned()),
            Load::Ready(_) => match &self.read_error {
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
            Load::Ready(releases) if releases.is_empty() => vec![EMPTY.to_owned()],
            Load::Ready(releases) => releases.iter().map(release_label).collect(),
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
            _ if release.is_none() => self
                .missing_release
                .as_ref()
                .map(|(ns, name)| vec![missing_release_note(ns, name)])
                .unwrap_or_default(),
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
            lines,
            truncated,
        }
    }

    /// Whether this view's pin can no longer read, so only a new view can.
    fn needs_reopen(&self) -> bool {
        matches!(self.pin, Some(Err(_))) || matches!(self.read_error, Some(HelmError::Changed))
    }

    fn selected_release(&self) -> Option<&HelmRelease> {
        match &self.releases {
            Load::Ready(releases) => releases.get(self.selected?),
            _ => None,
        }
    }

    /// Reads the list again, then the pane shown.
    pub(in crate::ui) fn refresh(&mut self, cx: &mut Context<Self>) {
        // Before the pin is back there is nothing to read with: its arrival starts the read.
        let Some(pin) = self.pin.clone() else {
            return;
        };
        // A list already read stays on screen while it is read again, and when that fails.
        if matches!(self.releases, Load::Ready(_)) {
            self.refreshing = true;
        } else {
            self.pane_task = None;
            self.releases = Load::Loading;
        }
        let core = self.core.clone();
        let cluster = self.cluster.clone();
        self.list_task = Some(cx.spawn(async move |this, cx| {
            let result = match pin {
                Ok(pin) => core.helm_read(&cluster, &pin, HelmQuery::List).await,
                Err(refused) => Err(refused),
            };
            let _ = this.update(cx, |view, cx| view.list_loaded(result, cx));
        }));
        cx.notify();
    }

    fn list_loaded(&mut self, result: Result<HelmOutput, HelmError>, cx: &mut Context<Self>) {
        let previous = self
            .selected_or_last()
            .map(|(name, namespace)| (name.to_owned(), namespace.to_owned()));
        self.refreshing = false;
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
            }) if releases.len() < shown => self.read_error = Some(HelmError::TimedOut),
            Ok(HelmOutput::Releases {
                releases,
                truncated,
                timed_out,
                limited,
            }) => {
                let pending = self.wanted.take();
                let notes: Vec<String> = timed_out
                    .then(|| TIMED_OUT_NOTE.to_owned())
                    .into_iter()
                    .chain(limited.iter().map(|limited| limited.note()))
                    .collect();
                self.limited = (!notes.is_empty()).then(|| notes.join(" "));
                self.read_at = Some(jiff::Timestamp::now());
                self.read_error = None;
                if let Some((namespace, name)) = pending {
                    if let Some(ix) = releases
                        .iter()
                        .position(|r| r.name == name && r.namespace == namespace)
                    {
                        self.missing_release = None;
                        self.selected = Some(ix);
                        self.list_scroll.scroll_to_item(ix, ScrollStrategy::Nearest);
                    } else {
                        self.missing_release = Some((namespace, name));
                        self.selected = None;
                    }
                } else {
                    self.missing_release = None;
                    self.selected = keep_selection(
                        &releases,
                        previous.as_ref().map(|(n, s)| (n.as_str(), s.as_str())),
                    );
                }
                self.last_selected = self
                    .selected
                    .and_then(|ix| releases.get(ix))
                    .map(|r| (r.name.clone(), r.namespace.clone()));
                self.truncated = truncated;
                self.releases = Load::Ready(releases);
                self.load_pane(cx);
            }
            Ok(_) if kept => self.read_error = Some(HelmError::BadOutput),
            Ok(_) => self.releases = Load::Failed(HelmError::BadOutput),
            Err(error) if kept => self.read_error = Some(error),
            Err(error) => self.releases = Load::Failed(error),
        }
        cx.notify();
    }

    fn selected_or_last(&self) -> Option<(&str, &str)> {
        self.last_selected
            .as_ref()
            .map(|(name, namespace)| (name.as_str(), namespace.as_str()))
    }

    fn load_pane(&mut self, cx: &mut Context<Self>) {
        self.pane_line = 0;
        self.pane_scroll.scroll_to_item(0, ScrollStrategy::Top);
        let Some(Ok(pin)) = self.pin.clone() else {
            self.pane_task = None;
            return;
        };
        let Some(release) = self.selected_release() else {
            self.pane_task = None;
            return;
        };
        let reference = match ReleaseRef::new(&release.name, &release.namespace) {
            Ok(reference) => reference,
            Err(error) => {
                self.pane_task = None;
                self.content = Load::Failed(error);
                cx.notify();
                return;
            }
        };
        let pane = self.pane;
        self.content = Load::Loading;
        let read = self
            .core
            .helm_read(&self.cluster, &pin, pane.query(reference));
        self.pane_task = Some(cx.spawn(async move |this, cx| {
            let result = read.await;
            let lines = match result {
                Ok(output) => {
                    cx.background_spawn(async move { Ok(pane_lines(pane, output)) })
                        .await
                }
                Err(error) => Err(error),
            };
            let _ = this.update(cx, |view, cx| {
                view.content = match lines {
                    Ok(lines) => Load::Ready(lines),
                    Err(error) => Load::Failed(error),
                };
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn select(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Load::Ready(releases) = &self.releases else {
            return;
        };
        let Some(release) = releases.get(ix) else {
            return;
        };
        self.missing_release = None;
        self.last_selected = Some((release.name.clone(), release.namespace.clone()));
        if self.selected != Some(ix) {
            self.selected = Some(ix);
            self.list_scroll.scroll_to_item(ix, ScrollStrategy::Nearest);
            self.load_pane(cx);
        }
    }

    /// Selects the release named, now if the list holds it, else once the list is read.
    pub(in crate::ui) fn select_when_ready(
        &mut self,
        namespace: &str,
        name: &str,
        cx: &mut Context<Self>,
    ) {
        self.missing_release = None;
        // The previous list stays ready while a refresh is in flight.
        if !self.refreshing && self.try_select_named(namespace, name, cx) {
            self.wanted = None;
        } else {
            self.wanted = Some((namespace.to_owned(), name.to_owned()));
        }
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
        let Some(ix) = releases
            .iter()
            .position(|r| r.name == name && r.namespace == namespace)
        else {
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

    fn step(&mut self, by: isize, cx: &mut Context<Self>) {
        let count = self.release_count();
        if count == 0 {
            return;
        }
        let at = self.selected.unwrap_or(0) as isize;
        self.select((at + by).clamp(0, count as isize - 1) as usize, cx);
    }

    fn page(&mut self, down: bool, cx: &mut Context<Self>) {
        let Load::Ready(lines) = &self.content else {
            return;
        };
        let last = lines.len().saturating_sub(1);
        self.pane_line = if down {
            (self.pane_line + PAGE).min(last)
        } else {
            self.pane_line.saturating_sub(PAGE)
        };
        self.pane_scroll
            .scroll_to_item(self.pane_line, ScrollStrategy::Top);
        cx.notify();
    }

    fn on_key(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let keys = &event.keystroke;
        if keys.modifiers.modified() {
            return;
        }
        match keys.key.as_str() {
            "left" => self.set_pane(self.pane.moved(-1), cx),
            "right" => self.set_pane(self.pane.moved(1), cx),
            "pagedown" => self.page(true, cx),
            "pageup" => self.page(false, cx),
            "r" => self.refresh(cx),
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
            .filter_map(|ix| {
                let release = releases.get(ix)?;
                let is_selected = selected == Some(ix);
                Some(
                    h_flex()
                        .id(("helm-release", ix))
                        .aria_label(release_label(release))
                        .h(px(ROW_HEIGHT))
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
                                .text_color(status_color(&release.status, &theme))
                                .child(format!(
                                    "#{} {}",
                                    release.revision,
                                    one_line(&release.status)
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
        range
            .map(|ix| {
                div()
                    .id(("helm-line", ix))
                    .h(px(LINE_HEIGHT))
                    .px_2()
                    .whitespace_nowrap()
                    .text_xs()
                    .font_family(theme.mono_font_family.clone())
                    .child(SharedString::from(lines.line(ix).to_owned()))
                    .into_any_element()
            })
            .collect()
    }

    fn message(&self, id: &'static str, text: String, cx: &App) -> AnyElement {
        div()
            .id(id)
            .p_3()
            .text_xs()
            .text_color(cx.theme().muted_foreground)
            .aria_label(text.clone())
            .child(text)
            .test_support()
            .into_any_element()
    }

    fn render_pane(&self, cx: &mut Context<Self>) -> AnyElement {
        match &self.content {
            _ if self.selected.is_none() => {
                if let Some((namespace, name)) = &self.missing_release {
                    self.message(
                        "helm-release-missing",
                        missing_release_note(namespace, name),
                        cx,
                    )
                } else {
                    div().into_any_element()
                }
            }
            Load::Loading => self
                .message("helm-pane-loading", PANE_LOADING.to_owned(), cx)
                .into_any_element(),
            Load::Failed(error) => self
                .message("helm-pane-error", error.to_string(), cx)
                .into_any_element(),
            Load::Ready(lines) => {
                uniform_list("helm-lines", lines.len(), cx.processor(Self::render_lines))
                    .track_scroll(&self.pane_scroll)
                    .size_full()
                    .into_any_element()
            }
        }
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
}

impl Render for HelmView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let count = self.release_count();
        let summary = match (&self.releases, self.truncated) {
            (Load::Loading, _) => "Loading…".to_owned(),
            (Load::Failed(_), _) => "Helm releases".to_owned(),
            (Load::Ready(_), true) if count >= MAX_ROWS => format!("First {MAX_ROWS} releases"),
            (Load::Ready(_), true) if count == 1 => "1 release, list incomplete".to_owned(),
            (Load::Ready(_), true) => format!("{count} releases, list incomplete"),
            (Load::Ready(_), false) if count == 1 => "1 release".to_owned(),
            (Load::Ready(_), false) => format!("{count} releases"),
        };
        let read_status = match &self.releases {
            Load::Ready(_) => self.status_text(),
            _ => String::new(),
        };
        let body = match &self.releases {
            Load::Loading => self
                .message("helm-loading", "Loading…".to_owned(), cx)
                .into_any_element(),
            Load::Failed(error) => self
                .message("helm-error", error.to_string(), cx)
                .into_any_element(),
            Load::Ready(_) if count == 0 => self
                .message(
                    if self.missing_release.is_some() {
                        "helm-release-missing"
                    } else {
                        "helm-empty"
                    },
                    self.missing_release.as_ref().map_or_else(
                        || EMPTY.to_owned(),
                        |(namespace, name)| missing_release_note(namespace, name),
                    ),
                    cx,
                )
                .into_any_element(),
            Load::Ready(_) => h_flex()
                .flex_1()
                .min_h_0()
                .items_start()
                .size_full()
                .child(
                    div()
                        // Half the dock, so a narrow one keeps room for the details.
                        .w(relative(0.5))
                        .min_w(px(LIST_MIN_WIDTH))
                        .max_w(px(LIST_MAX_WIDTH))
                        .flex_none()
                        .h_full()
                        .border_r_1()
                        .border_color(theme.border)
                        .child(
                            uniform_list("helm-releases", count, cx.processor(Self::render_rows))
                                .track_scroll(&self.list_scroll)
                                .size_full(),
                        ),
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
                                        Pane::Details => {
                                            button.on_click(registry::on_click(ShowHelmDetails))
                                        }
                                        Pane::History => {
                                            button.on_click(registry::on_click(ShowHelmHistory))
                                        }
                                        Pane::Values => {
                                            button.on_click(registry::on_click(ShowHelmValues))
                                        }
                                        Pane::Manifest => {
                                            button.on_click(registry::on_click(ShowHelmManifest))
                                        }
                                    }
                                })),
                        )
                        .child(div().flex_1().min_h_0().child(self.render_pane(cx)))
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
                .into_any_element(),
        };
        v_flex()
            .id("helm-releases-view")
            .aria_label("Helm releases")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .on_action(cx.listener(|view, _: &SelectNext, _, cx| view.step(1, cx)))
            .on_action(cx.listener(|view, _: &SelectPrev, _, cx| view.step(-1, cx)))
            .on_action(cx.listener(|view, _: &SelectFirst, _, cx| view.select(0, cx)))
            .on_action(cx.listener(|view, _: &SelectLast, _, cx| {
                let last = view.release_count().saturating_sub(1);
                view.select(last, cx);
            }))
            .size_full()
            .child(
                h_flex()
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
                            .text_color(if self.read_error.is_some() {
                                theme.danger
                            } else {
                                theme.muted_foreground
                            })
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
                    .child(
                        Button::new("helm-refresh")
                            .ghost()
                            .xsmall()
                            .label("Refresh")
                            .tooltip("Read the releases again (R)")
                            .on_click(registry::on_click(RefreshHelmReleases)),
                    ),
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

#[cfg(test)]
mod tests {
    use flint_core::helm::{
        HelmDetails, HelmError, HelmOutput, HelmRelease, HelmRevision, MASK, mask_values,
    };
    use flint_core::problems::{HelmIssue, Problem, ProblemId, ProblemKind, ProblemSubject};
    use gpui_kit::{AppContext as _, Entity, TestAppContext};
    use serde_json::json;

    use crate::ui::dock::DockItem as _;
    use crate::ui::support_tests::{TestWorkspace, open_workspace};

    use super::{
        HISTORY_INCOMPLETE, HelmView, Lines, Load, NO_VALUES, Pane, TIMED_OUT_NOTE, details_text,
        helm_problems_changed, history_text, keep_selection, pane_lines, release_label,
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
            affected: 0,
            reason: None,
            since: None,
        }
    }

    #[test]
    fn losing_and_recovering_telemetry_does_not_trigger_a_read() {
        let failed = || Arc::<[Problem]>::from([helm_problem(HelmIssue::Failed)]);
        let mut previous = failed();
        assert!(!helm_problems_changed(&mut previous, None));
        assert!(!helm_problems_changed(&mut previous, Some(failed())));
        assert!(helm_problems_changed(&mut previous, Some(Arc::default())));
    }

    #[test]
    fn only_changes_to_helm_problems_trigger_a_read() {
        let mut previous = Arc::default();
        let failed = helm_problem(HelmIssue::Failed);
        let node = Problem {
            id: ProblemId {
                cluster: "c".into(),
                kind: ProblemKind::NodeNotReady,
                subject: ProblemSubject::Node {
                    name: "worker".into(),
                    uid: None,
                },
            },
            ..failed.clone()
        };
        let mut changed =
            |problems: Vec<Problem>| helm_problems_changed(&mut previous, Some(problems.into()));
        assert!(!changed(vec![]));
        assert!(changed(vec![failed.clone()]));
        assert!(!changed(vec![node, failed.clone()]));
        assert!(!changed(vec![failed]));
        assert!(changed(vec![helm_problem(HelmIssue::StuckPending)]));
        assert!(changed(vec![]));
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
        let values = HelmOutput::Text(masked.as_str().into());
        let manifest = HelmOutput::Text(manifest_yaml.into());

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
        t.dispatch(
            cx,
            "workspace::ShowHelmReleases",
            json!({"cluster": "kind-beta"}),
        )
        .unwrap();
        t.wait_for_element(cx, "helm-releases-view").await;
        let view = t
            .workspace
            .read_with(cx, |ws, cx| ws.dock_view().read(cx).active_helm().cloned())
            .unwrap();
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

        // A release the list lacks selects nothing and shows a missing-release notice.
        view.update(cx, |view, cx| {
            view.select_when_ready("demo", "gone", cx);
            view.list_loaded(Ok(list()), cx);
            assert!(view.wanted.is_none());
        });
        assert_eq!(selected(cx), None);
        t.wait_for_element(cx, "helm-release-missing").await;
        assert_eq!(
            t.label(cx, "helm-release-missing").as_deref(),
            Some(super::missing_release_note("demo", "gone").as_str())
        );
        // Asking for one it holds, or reading again, clears the notice.
        view.update(cx, |view, cx| view.select_when_ready("demo", "api", cx));
        assert!(view.read_with(cx, |view, _| view.missing_release.is_none()));
        view.update(cx, |view, cx| {
            view.select_when_ready("demo", "gone", cx);
            view.list_loaded(Ok(list()), cx);
            assert!(view.missing_release.is_some());
            view.list_loaded(Ok(list()), cx);
            assert!(view.missing_release.is_none());
        });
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
                assert_eq!(view.wanted, Some(("shop".into(), "web".into())));
                view.list_loaded(
                    Ok(HelmOutput::Releases {
                        releases: [release("api", "shop"), release("web", "shop")].into(),
                        truncated: false,
                        timed_out: false,
                        limited: Vec::new(),
                    }),
                    cx,
                );
            });
            let selected = view
                .read(cx)
                .selected_release()
                .map(|r| (r.namespace.clone(), r.name.clone()));
            assert_eq!(selected, Some(("shop".into(), "web".into())));
        })
        .unwrap();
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
            limited: Vec::new(),
        };

        view.update(cx, |view, cx| {
            view.list_loaded(Ok(list(&["api"])), cx);
            view.refreshing = true;
            view.select_when_ready("demo", "web", cx);
            assert_eq!(view.selected, Some(0));
            view.list_loaded(Ok(list(&["api", "web"])), cx);
            assert_eq!(view.selected, Some(1));
            assert!(view.wanted.is_none());

            view.select_when_ready("demo", "api", cx);
            assert_eq!(view.selected, Some(0));
            assert!(view.wanted.is_none());

            view.select_when_ready("demo", "missing", cx);
            view.list_loaded(Err(HelmError::NotRead), cx);
            assert!(view.wanted.is_none());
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
    fn a_refresh_keeps_the_selected_release() {
        let releases = [release("a", "x"), release("web", "y"), release("web", "z")];
        assert_eq!(keep_selection(&releases, Some(("web", "z"))), Some(2));
        assert_eq!(keep_selection(&releases, Some(("gone", "z"))), Some(0));
        assert_eq!(keep_selection(&[], Some(("web", "z"))), None);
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
        let lines = pane_lines(Pane::Values, HelmOutput::Text("".into()));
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

    #[gpui_kit::test]
    async fn missing_requested_release_shows_notice_and_selects_nothing(cx: &mut TestAppContext) {
        use gpui_kit::test::TestWindowExt as _;

        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let view = open_helm(cx, &t);

        view.update(cx, |view, cx| {
            view.select_when_ready("demo", "gone", cx);
            view.list_loaded(
                Ok(HelmOutput::Releases {
                    releases: Arc::from([release("other", "demo")]),
                    truncated: false,
                    timed_out: false,
                    limited: Vec::new(),
                }),
                cx,
            );
        });

        let expected = super::missing_release_note("demo", "gone");
        let state = view.read_with(cx, |view, _| view.view_state());
        assert_eq!(state.release, None, "must not select another release");
        assert_eq!(state.lines, vec![expected.clone()]);

        cx.update_window(t.window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                window
                    .try_find("helm-release-missing")
                    .expect("missing release notice is rendered")
                    .label(),
                Some(expected.as_str())
            );
        })
        .unwrap();

        // Picking an existing release clears the missing notice.
        view.update(cx, |view, cx| view.select(0, cx));
        let selected = view.read_with(cx, |view, _| view.view_state());
        assert_eq!(selected.release.as_deref(), Some("demo/other"));
    }
}
