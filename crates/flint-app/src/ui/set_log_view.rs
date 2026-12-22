//! One workload's logs across clusters (#1345), in one dock tab: the same workload read on each
//! member of a cluster set, or on each cluster a grouped problem row shows it on, its lines merged
//! by time, each one labelled with its cluster.
//!
//! Each member is its own core log session, so it keeps that session's per-stream retry, and
//! each is bound the way a problem row's Logs are (#1332): opened through
//! [`flint_core::CoreHandle::open_logs_read`] on what the member was read on, and, for a set,
//! through the core bound to the admitted member. The core gives the session only a client the
//! cluster already has (its own, or its kept read client while it is kept watching), so nothing
//! here signs in or runs an exec plugin, and a change of the cluster's definition ends that
//! member's stream as a cluster error while the others go on.
//!
//! The fan-out is bounded: at most [`MAX_MEMBERS`] member sessions, each asking for at most
//! [`TAIL_LINES`] lines per container to start with, and the tab keeps at most [`MEMBER_LINES`]
//! of each member's newest lines. The members share one session's buffer caps, so the tab shown
//! holds no more than any other log tab, and a tab not shown does not merge until it is.

// module-tests: set_log_view_tests.rs

use std::cell::Cell;
use std::ops::Range;
use std::sync::Arc;

use flint_core::logs::{LineSource, LogLines, LogOrder, LogSnapshot, LogState};
use flint_core::{ClusterId, LogSession, LogSubject};
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};
use gpui_kit::*;
use jiff::Timestamp;

use super::dock::{DockItem, TabKey, TabStatus};
use super::log_model::Unread;
use super::registry::{self, RetrySetLogStreams};
use super::text_size::at_base;

#[cfg(test)]
#[path = "set_log_view_tests.rs"]
mod tests;

/// Most clusters one tab reads: a cluster set's own cap.
pub const MAX_MEMBERS: usize = 5;
/// Why a cluster past [`MAX_MEMBERS`] is not read.
pub const OVER_CAP: &str = "one tab reads at most 5 clusters";
/// The newest lines each container starts with on each member.
pub const TAIL_LINES: i64 = 500;
/// The newest lines of each member the tab keeps.
pub const MEMBER_LINES: usize = 2_000;
/// Lines the automation state carries: every state read copies them.
#[cfg(any(test, feature = "automation"))]
const STATE_MAX_LINES: usize = 200;
const LINE_HEIGHT: f32 = 18.;

/// The workload kinds Open Set Workload Logs takes, as list kinds name them.
pub const KIND_NAMES: [&str; 5] = [
    "deployments",
    "statefulsets",
    "daemonsets",
    "replicasets",
    "jobs",
];

/// The logs kind [`KIND_NAMES`] names.
pub fn kind_of(name: &str) -> Option<flint_core::WorkloadKind> {
    use flint_core::WorkloadKind as K;
    Some(match name {
        "deployments" => K::Deployment,
        "statefulsets" => K::StatefulSet,
        "daemonsets" => K::DaemonSet,
        "replicasets" => K::ReplicaSet,
        "jobs" => K::Job,
        _ => return None,
    })
}

/// What a merged log tab reads: one workload, on these clusters, opened from `origin`. Opening
/// the same request again shows the open tab.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SetLogRequest {
    /// The cluster it was opened from, whose tab chip it carries: the first member.
    pub origin: ClusterId,
    pub subject: LogSubject,
    /// Every cluster read, in the order they were asked for.
    pub clusters: Vec<ClusterId>,
}

impl SetLogRequest {
    /// The workload as its title names it: `kind namespace/name`, or the selector.
    pub fn workload(&self) -> String {
        use flint_core::PodSet;
        match &self.subject {
            LogSubject::Workload(target) => match &target.pods {
                PodSet::Workload { kind, name } => {
                    format!("{} {}/{name}", kind.name(), target.namespace)
                }
                PodSet::Selector(selector) => format!("{}: {selector}", target.namespace),
            },
            LogSubject::Pod(target) => format!("Pod {}/{}", target.namespace, target.pod),
        }
    }

    /// Follow from the newest [`TAIL_LINES`] lines of each container, as one of `reading`
    /// sessions that share one tab's buffer.
    pub fn options(reading: usize) -> flint_core::LogOptions {
        flint_core::LogOptions {
            tail_lines: Some(TAIL_LINES),
            buffer_share: reading.clamp(1, MAX_MEMBERS) as u32,
            ..Default::default()
        }
    }
}

/// One cluster the tab reads, or was refused for.
pub struct MemberLogs {
    pub cluster: ClusterId,
    /// The cluster as the tab labels its lines.
    pub shown: String,
    /// Its session, or why it was not opened.
    pub source: Result<LogSession, String>,
}

struct Member {
    cluster: ClusterId,
    shown: SharedString,
    session: Option<LogSession>,
    refused: Option<String>,
    /// Its latest snapshot; `None` for a member not read.
    snapshot: Option<Arc<LogSnapshot>>,
    /// Its newest lines, as taken from the buffer `taken` names.
    newest: Vec<SetLine>,
    /// The first and end ids of the lines `newest` was taken from: the same ones need no new read.
    taken: Option<(u64, u64)>,
}

impl Member {
    /// Takes the newest lines from the latest snapshot if its lines changed. Whether it did.
    fn take_newest(&mut self, ix: usize) -> bool {
        let (Some(session), Some(snapshot)) = (&self.session, &self.snapshot) else {
            return false;
        };
        let cutoff = session.trim_cutoff();
        let lines = &snapshot.lines;
        let held = (lines.first_id().max(cutoff), lines.end_id());
        if self.taken == Some(held) {
            return false;
        }
        self.newest = newest_lines(ix, lines, cutoff, MEMBER_LINES);
        self.taken = Some(held);
        true
    }

    /// Its failed streams a retry can still reach: none once its session has ended.
    fn failed_streams(&self) -> impl Iterator<Item = (&LogSession, &flint_core::StreamStatus)> {
        let session = self.session.as_ref().filter(|s| s.can_retry());
        let pods = self
            .snapshot
            .as_ref()
            .filter(|s| !s.state.has_ended())
            .and_then(|s| s.pods.as_ref());
        session.zip(pods).into_iter().flat_map(|(session, pods)| {
            pods.streams
                .iter()
                .filter(|s| s.has_failed())
                .map(move |stream| (session, stream))
        })
    }
}

/// One line of the merged view.
#[derive(Debug, Clone, PartialEq)]
pub struct SetLine {
    /// Index of its member.
    pub member: usize,
    pub timestamp: Option<Timestamp>,
    pub source: Option<Arc<LineSource>>,
    pub text: Arc<str>,
}

/// The newest `keep` lines of member `member` from `cutoff` on, in its own merged order: by time,
/// a line without a timestamp kept after the line before it in its own stream. Reads only those
/// lines, however many the buffer holds. Each line carries the time it sorts by: its own, else
/// the one before it; lines before the first timestamp take that one, so they do not all sort
/// ahead of every other member's lines.
pub fn newest_lines(member: usize, lines: &LogLines, cutoff: u64, keep: usize) -> Vec<SetLine> {
    let ordered = lines.trimmed(cutoff).ordered(LogOrder::Merged);
    let len = ordered.len();
    let kept: Vec<_> = ordered.shown(len.saturating_sub(keep), len).collect();
    let mut last = kept.iter().find_map(|(_, line)| line.timestamp);
    kept.into_iter()
        .map(|(_, line)| {
            last = line.timestamp.or(last);
            SetLine {
                member,
                timestamp: last,
                source: line.source.clone(),
                text: line.text.clone(),
            }
        })
        .collect()
}

/// The members' lines ([`newest_lines`]) merged by time; lines of the same time keep their
/// members' order, and each member's own order.
pub fn merge<'a>(members: impl IntoIterator<Item = &'a [SetLine]>) -> Vec<SetLine> {
    let mut merged: Vec<_> = members.into_iter().flatten().cloned().collect();
    // Stable: equal times keep the order they were pushed in, member by member.
    merged.sort_by_key(|line| line.timestamp);
    merged
}

/// What a member's session does not read.
fn unread_by(member: &Member) -> Unread {
    let mut unread = Unread::default();
    match &member.snapshot {
        None => unread.clusters = 1,
        Some(snapshot) => match (&snapshot.state, &snapshot.pods) {
            (LogState::Ended { error: Some(_), .. } | LogState::PodReplaced { .. }, _) => {
                unread.clusters = 1;
            }
            (LogState::Ended { .. }, _) => unread = unread_streams(snapshot),
            (LogState::Reconnecting { error: Some(_), .. }, _) => unread.reconnecting = 1,
            // Its pods are not known yet.
            (LogState::Connecting, _) | (_, None) => unread.connecting = 1,
            (_, Some(_)) => unread = unread_streams(snapshot),
        },
    }
    unread
}

/// The streams `snapshot`'s session does not read. One that ended opens none any more, so only
/// those that failed are left, and one that ended on an error is not read as a whole.
fn unread_streams(snapshot: &LogSnapshot) -> Unread {
    let Some(pods) = &snapshot.pods else {
        return Unread::default();
    };
    match &snapshot.state {
        LogState::Ended { error: None, .. } => Unread {
            failed: pods.failed(),
            ..Unread::default()
        },
        state if state.has_ended() => Unread::default(),
        _ => Unread::of(pods),
    }
}

/// Whether nothing of `member` can be read: it was refused, its session failed, or every one of
/// its streams did.
fn has_failed(member: &Member) -> bool {
    member.snapshot.as_ref().is_none_or(|snapshot| {
        unread_by(member).clusters > 0 || snapshot.workload_stream_error().is_some()
    })
}

/// What a member's session says of itself, in a few words.
pub fn member_status(snapshot: &LogSnapshot) -> String {
    let base = match &snapshot.state {
        LogState::Connecting => "connecting".to_owned(),
        LogState::Streaming => match snapshot.pods.as_ref() {
            Some(pods) if pods.pods == 0 => "no pods".to_owned(),
            Some(pods) => format!("{} of {} streams live", pods.live(), pods.streams.len()),
            None => "streaming".to_owned(),
        },
        LogState::Reconnecting { error, .. } => match error {
            Some(error) => format!("reconnecting: {error}"),
            None => "reconnecting".to_owned(),
        },
        LogState::Waiting { .. } => "waiting for its container to start".to_owned(),
        LogState::PodReplaced { pod } => format!("ended: {pod} was replaced"),
        LogState::Ended { error: Some(e), .. } => format!("ended: {e}"),
        LogState::Ended { .. } => "ended".to_owned(),
    };
    let mut parts = vec![base];
    // The containers past the stream limit are said below, with the limit.
    let mut unread = unread_streams(snapshot);
    let capped = snapshot.pods.as_ref().map_or(0, |pods| pods.capped);
    unread.unread = unread.unread.saturating_sub(capped);
    parts.extend(unread.text());
    // Containers with no stream at all: what is not read is said, never left out.
    if let Some(pods) = &snapshot.pods
        && !snapshot.state.has_ended()
    {
        if pods.waiting > 0 {
            parts.push(format!("{} waiting to start", pods.waiting));
        }
        if pods.capped > 0 {
            parts.push(format!(
                "{} not read (at most {} streams at once)",
                pods.capped, pods.max_streams
            ));
        }
    }
    parts.join(", ")
}

/// The tab's status from its members'. What they leave unread decides first ([`Unread::status`]),
/// whatever the others do: all of it failed is failed, and anything missing is amber. Only a tab
/// that misses nothing connects, is live or has ended.
fn combined_status(members: &[Member]) -> TabStatus {
    let any = |is: fn(&LogState) -> bool| {
        let mut states = members.iter().filter_map(|m| m.snapshot.as_ref());
        states.any(|snapshot| is(&snapshot.state))
    };
    let reads = any(|state| matches!(state, LogState::Streaming));
    let reconnects = any(|state| matches!(state, LogState::Reconnecting { .. }));
    if members.iter().all(has_failed) {
        return TabStatus::Failed;
    }
    match unread(members).status() {
        // Amber too, and says that none is read right now.
        TabStatus::Partial | TabStatus::Live if reconnects && !reads => TabStatus::Retrying,
        TabStatus::Live if !reads => TabStatus::Ended,
        status => status,
    }
}

/// What the tab does not read, all members together.
fn unread(members: &[Member]) -> Unread {
    let mut all = Unread::default();
    members.iter().for_each(|member| all.add(unread_by(member)));
    all
}

pub struct SetLogView {
    focus: FocusHandle,
    request: SetLogRequest,
    members: Vec<Member>,
    lines: Vec<SetLine>,
    /// Whether the dock shows this tab. One it does not show takes snapshots without merging.
    shown: Cell<bool>,
    /// Snapshots arrived since `lines` was merged.
    stale: bool,
    /// Times the members' lines were merged.
    #[cfg(test)]
    merges: usize,
    scroll: UniformListScrollHandle,
    _pumps: Vec<Task<()>>,
}

impl SetLogView {
    pub fn new(request: SetLogRequest, members: Vec<MemberLogs>, cx: &mut Context<Self>) -> Self {
        let mut pumps = Vec::new();
        let mut reading = 0;
        let members = members
            .into_iter()
            .enumerate()
            .map(|(ix, member)| {
                // Every cluster asked for is listed; past the cap, a session is dropped, which
                // ends it, and the cluster says why it is not read.
                let (session, refused) = match member.source {
                    Ok(_) if reading >= MAX_MEMBERS => (None, Some(OVER_CAP.to_owned())),
                    Ok(session) => {
                        reading += 1;
                        (Some(session), None)
                    }
                    Err(why) => (None, Some(why)),
                };
                let snapshot = session.as_ref().map(LogSession::peek);
                if let Some(session) = &session {
                    pumps.push(Self::pump(ix, session, cx));
                }
                Member {
                    cluster: member.cluster,
                    shown: member.shown.into(),
                    session,
                    refused,
                    snapshot,
                    newest: Vec::new(),
                    taken: None,
                }
            })
            .collect();
        let mut view = Self {
            focus: cx.focus_handle(),
            request,
            members,
            lines: Vec::new(),
            shown: Cell::new(false),
            stale: true,
            #[cfg(test)]
            merges: 0,
            scroll: UniformListScrollHandle::new(),
            _pumps: pumps,
        };
        view.refresh(cx);
        view
    }

    fn pump(ix: usize, session: &LogSession, cx: &mut Context<Self>) -> Task<()> {
        let mut updates = session.updates();
        cx.spawn(async move |this, cx| {
            while updates.changed().await {
                let snapshot = updates.latest();
                if this
                    .update(cx, |view, cx| view.set_snapshot(ix, snapshot, cx))
                    .is_err()
                {
                    break;
                }
            }
        })
    }

    fn set_snapshot(&mut self, ix: usize, snapshot: Arc<LogSnapshot>, cx: &mut Context<Self>) {
        let Some(member) = self.members.get_mut(ix) else {
            return;
        };
        member.snapshot = Some(snapshot);
        self.stale = true;
        // A tab not shown merges when it is drawn next.
        if self.shown.get() {
            self.refresh(cx);
        }
        cx.notify();
    }

    /// Merges what arrived since the last merge, reading again only the members whose lines
    /// changed, and follows the newest line if it was in view.
    fn refresh(&mut self, cx: &App) {
        if !std::mem::take(&mut self.stale) {
            return;
        }
        let mut changed = false;
        for (ix, member) in self.members.iter_mut().enumerate() {
            changed |= member.take_newest(ix);
        }
        if !changed {
            return;
        }
        let follow = self.at_end(cx);
        self.lines = merge(self.members.iter().map(|m| m.newest.as_slice()));
        #[cfg(test)]
        {
            self.merges += 1;
        }
        if follow && !self.lines.is_empty() {
            self.scroll
                .scroll_to_item(self.lines.len() - 1, ScrollStrategy::Bottom);
        }
    }

    /// Whether the newest line is in view, so new lines keep it there.
    fn at_end(&self, cx: &App) -> bool {
        let state = self.scroll.0.borrow();
        let offset = state.base_handle.offset();
        let max = state.base_handle.max_offset();
        -offset.y >= max.y - at_base(LINE_HEIGHT).to_pixels(cx.theme().font_size)
    }

    #[cfg(test)]
    pub fn request(&self) -> &SetLogRequest {
        &self.request
    }

    /// Tells every member's session whether this tab is the one shown: the shared log budget
    /// trims the sessions of tabs not shown first.
    pub fn set_shown(&self, shown: bool) {
        self.shown.set(shown);
        for session in self.members.iter().filter_map(|m| m.session.as_ref()) {
            session.set_shown(shown);
        }
    }

    /// Asks each member's failed pod streams to start again: each session's own retry.
    pub fn retry_failed(&mut self, cx: &mut Context<Self>) {
        for (session, stream) in self.members.iter().flat_map(Member::failed_streams) {
            session.retry_stream(stream.source.pod(), &stream.uid, stream.source.container());
        }
        cx.notify();
    }

    /// Whether this tab still answers for its request, so opening it again shows it: every
    /// cluster asked for is read and none has ended. Otherwise opening it again makes a new tab,
    /// which tries each cluster again.
    pub fn answers_again(&self) -> bool {
        self.members.iter().all(|m| {
            m.session.is_some() && m.snapshot.as_ref().is_none_or(|s| !s.state.has_ended())
        })
    }

    /// Whether this tab has a session at work on `cluster`: what a disconnect of it would end.
    pub fn live_on(&self, cluster: &str) -> bool {
        self.live_session(cluster).is_some()
    }

    /// Whether this tab has a session at work on any cluster: what closing it would end.
    pub fn is_at_work(&self) -> bool {
        self.members.iter().any(|m| self.live_on(&m.cluster))
    }

    /// The server that session was opened on, if it was opened on one of its own.
    pub fn live_server(&self, cluster: &str) -> Option<Option<String>> {
        let server = self.live_session(cluster)?.pinned_server()?;
        Some(server.map(str::to_owned))
    }

    fn live_session(&self, cluster: &str) -> Option<&LogSession> {
        self.members
            .iter()
            .filter(|m| m.cluster == cluster)
            .filter(|m| m.snapshot.as_ref().is_none_or(|s| !s.state.has_ended()))
            .find_map(|m| m.session.as_ref())
    }

    /// No member's session is at work: nothing more will come from any of them.
    pub fn has_ended(&self) -> bool {
        self.members.iter().all(|m| {
            m.session.is_none() || m.snapshot.as_ref().is_some_and(|s| s.state.has_ended())
        })
    }

    fn has_failed_streams(&self) -> bool {
        self.members
            .iter()
            .any(|m| m.failed_streams().next().is_some())
    }

    /// Each member as the header says it: its name and what it is doing, or why it is not read.
    pub fn member_lines(&self) -> Vec<(String, String)> {
        self.members
            .iter()
            .map(|m| {
                let status = match (&m.refused, &m.snapshot) {
                    (Some(why), _) => format!("not read: {why}"),
                    (None, Some(snapshot)) => member_status(snapshot),
                    (None, None) => "not read".to_owned(),
                };
                (m.shown.to_string(), status)
            })
            .collect()
    }

    /// The tab's status as the window's state reports it.
    #[cfg(any(test, feature = "automation"))]
    pub fn status_state(&self) -> (super::view_state::TabStatusState, String) {
        use super::view_state::TabStatusState as S;
        let text = self.status_text();
        let state = match combined_status(&self.members) {
            TabStatus::Starting => S::Connecting,
            TabStatus::Live | TabStatus::Partial => S::Streaming,
            TabStatus::Read => S::Read,
            TabStatus::Retrying => S::Reconnecting {
                attempt: 0,
                back_off: false,
                reason: Some(text.clone()),
            },
            TabStatus::Ended => S::Ended {
                reason: None,
                pod_deleted: false,
            },
            TabStatus::Failed => S::Failed {
                reason: text.clone(),
            },
        };
        (state, text)
    }

    fn status_text(&self) -> String {
        let reading = self.members.iter().filter(|m| m.session.is_some()).count();
        // From the snapshots, so a tab not merged while hidden still counts right.
        let lines: usize = self
            .members
            .iter()
            .filter_map(|m| m.snapshot.as_ref())
            .map(|s| s.lines.len().min(MEMBER_LINES))
            .sum();
        format!(
            "{lines} lines from {reading} of {} clusters",
            self.members.len()
        )
    }

    /// The tab as the window's state reports it.
    #[cfg(any(test, feature = "automation"))]
    pub fn view_state(&self) -> super::view_state::SetLogsTabState {
        use super::view_state::{SetLogLineState, SetLogMemberState, SetLogsTabState};
        let skip = self.lines.len().saturating_sub(STATE_MAX_LINES);
        SetLogsTabState {
            workload: self.request.workload(),
            members: self
                .members
                .iter()
                .zip(self.member_lines())
                .map(|(m, (shown, status))| SetLogMemberState {
                    cluster: m.cluster.to_string(),
                    shown,
                    status,
                    reading: m.session.is_some(),
                })
                .collect(),
            total: self.lines.len(),
            last_lines: self.lines[skip..]
                .iter()
                .map(|line| SetLogLineState {
                    cluster: self.members[line.member].cluster.to_string(),
                    source: line.source.as_ref().map(|s| s.label().to_owned()),
                    text: line.text.to_string(),
                })
                .collect(),
        }
    }

    fn render_lines(
        &mut self,
        range: Range<usize>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let theme = cx.theme();
        range
            .filter_map(|ix| {
                let line = self.lines.get(ix)?;
                let member = &self.members[line.member];
                let prefix = match &line.source {
                    Some(source) => format!("[{}] {} ", member.shown, source.label()),
                    None => format!("[{}] ", member.shown),
                };
                Some(
                    h_flex()
                        .id(("set-log-line", ix))
                        .h(at_base(LINE_HEIGHT))
                        .px_2()
                        .gap_2()
                        .whitespace_nowrap()
                        .text_xs()
                        .font_family(theme.mono_font_family.clone())
                        .child(
                            div()
                                .flex_none()
                                .text_color(theme.muted_foreground)
                                .child(prefix),
                        )
                        .child(div().child(SharedString::from(line.text.to_string())))
                        .into_any_element(),
                )
            })
            .collect()
    }
}

impl Focusable for SetLogView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl DockItem for SetLogView {
    fn tab_key(&self) -> TabKey {
        TabKey::SetLogs(self.request.clone())
    }

    fn tab_title(&self) -> SharedString {
        let name = match &self.request.subject {
            LogSubject::Workload(target) => match &target.pods {
                flint_core::PodSet::Workload { name, .. } => name.clone(),
                flint_core::PodSet::Selector(selector) => selector.clone(),
            },
            LogSubject::Pod(target) => target.pod.clone(),
        };
        let reading = self.members.iter().filter(|m| m.session.is_some()).count();
        let of = match reading == self.members.len() {
            true => format!("{reading} clusters"),
            false => format!("{reading} of {} clusters", self.members.len()),
        };
        format!("{} on {of}", flint_core::display::single_line(&name)).into()
    }

    fn tab_tooltip(&self) -> SharedString {
        let names: Vec<_> = self.members.iter().map(|m| m.shown.to_string()).collect();
        format!(
            "Logs of {} on {}, merged by time. Read-only.",
            flint_core::display::single_line(&self.request.workload()),
            names.join(", ")
        )
        .into()
    }

    fn tab_status(&self) -> TabStatus {
        combined_status(&self.members)
    }

    fn answers_again(&self) -> bool {
        SetLogView::answers_again(self)
    }

    fn tab_status_text(&self) -> String {
        let text = self.status_text();
        match self.tab_gap() {
            Some(gap) => format!("{text}, {gap}"),
            None => text,
        }
    }

    fn tab_gap(&self) -> Option<String> {
        unread(&self.members).text()
    }

    fn tab_focus(&self) -> FocusHandle {
        self.focus.clone()
    }

    /// Each member retries on its own; the tab is opened again from its row or set.
    fn can_restart(&self) -> bool {
        false
    }
}

impl Render for SetLogView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.refresh(cx);
        let theme = cx.theme().clone();
        let members = self
            .member_lines()
            .into_iter()
            .enumerate()
            .map(|(ix, (shown, status))| {
                let label = format!("{shown}: {status}");
                div()
                    .id(("set-log-member", ix))
                    .truncate()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .aria_label(label.clone())
                    .child(label)
                    .test_support()
            });
        let retry = self.has_failed_streams().then(|| {
            Button::new("set-log-retry")
                .label("Retry Failed Streams")
                .xsmall()
                .ghost()
                .on_click(registry::on_click(RetrySetLogStreams))
        });
        let count = self.lines.len();
        v_flex()
            .id("set-logs")
            .track_focus(&self.focus)
            .size_full()
            .min_w_0()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(
                v_flex()
                    .px_2()
                    .py_1()
                    .gap_0p5()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().text_sm().child(format!(
                                "{} · {}",
                                self.request.workload(),
                                self.status_text()
                            )))
                            .children(retry),
                    )
                    .children(members),
            )
            .child(
                uniform_list("set-log-lines", count, cx.processor(Self::render_lines))
                    .track_scroll(&self.scroll)
                    .flex_1()
                    .min_h_0(),
            )
    }
}
