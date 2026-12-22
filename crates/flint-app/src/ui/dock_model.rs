//! The pure parts of the bottom dock (#13; UP-42): which cluster a tab's session runs on and
//! whether its context still points there, how a tab is titled, and how the tab list names a
//! tab. No GPUI types, so all of it is testable without a window; the dock (`dock.rs`) draws
//! with them.

use std::collections::{HashMap, HashSet};

use flint_core::{ClusterId, display};

/// The longest tab title, in characters, before its middle is cut. The cluster chip is drawn
/// beside it ([`chip_labels`]); with both at their longest, two and a half tabs fit in a dock
/// 860 points wide (more as usual names are shorter).
pub const TITLE_CHARS: usize = 26;
/// The longest cluster name in a chip, in characters, before its middle is cut.
pub const CHIP_CHARS: usize = 16;
/// The longest part a chip adds to tell two clusters with the same name apart.
const CHIP_EXTRA_CHARS: usize = 12;

/// How a tab's session is doing, shown as a dot on the tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabStatus {
    Starting,
    Live,
    /// At work, but part of what it should read is missing: some of a workload's log streams
    /// failed or are not read ([`super::dock::DockItem::tab_gap`] says which).
    Partial,
    /// Read once and not watched since: what the tab shows may have changed on the cluster.
    Read,
    Retrying,
    Ended,
    Failed,
}

impl TabStatus {
    /// The status in a word, for the tab list.
    pub fn word(self) -> &'static str {
        match self {
            TabStatus::Starting => "starting",
            TabStatus::Live => "live",
            TabStatus::Partial => "live in part",
            TabStatus::Read => "read",
            TabStatus::Retrying => "reconnecting",
            TabStatus::Ended => "ended",
            TabStatus::Failed => "failed",
        }
    }
}

/// Whether an open tab in `status` answers for its request, so opening the request again shows
/// it: while its session starts, runs or retries, and once a read that ends on its own (previous
/// logs) has ended. A tab that failed, or a stream or shell that ended, keeps its output, and
/// opening the request again opens a fresh tab beside it.
pub fn reopens(status: TabStatus, reads_to_end: bool) -> bool {
    match status {
        TabStatus::Starting
        | TabStatus::Live
        | TabStatus::Partial
        | TabStatus::Read
        | TabStatus::Retrying => true,
        TabStatus::Ended => reads_to_end,
        TabStatus::Failed => false,
    }
}

/// Whether closing a tab in `status` ends a session still at work: a shell, or a log tab
/// that follows its stream, while it starts, runs or reconnects. A tab that ended or failed
/// holds only output, and previous logs (`reads_to_end`) end on their own.
pub fn ends_a_session(status: TabStatus, reads_to_end: bool) -> bool {
    !reads_to_end
        && matches!(
            status,
            TabStatus::Starting | TabStatus::Live | TabStatus::Partial | TabStatus::Retrying
        )
}

/// The width the tab strip leaves for its hidden-tabs count when some tabs do not fit.
pub const STRIP_CONTROLS: f32 = 2. * STRIP_EDGE + STRIP_COUNT;
/// The width of the chevron at each end of the strip.
pub const STRIP_EDGE: f32 = 16.;
/// The width of the hidden-tabs button.
pub const STRIP_COUNT: f32 = 52.;
/// The width of the buttons that end the tab bar (the tab list, maximize and hide), until it is measured.
pub const BAR_BUTTONS: f32 = 88.;
/// Pixels of wheel or trackpad travel that move the strip by one tab.
pub const STRIP_STEP: f32 = 24.;

/// Which tabs the strip shows: whole tabs from `first`, never half of one.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct StripFit {
    /// The first tab shown.
    pub first: usize,
    /// How many tabs are shown.
    pub shown: usize,
    /// How many tabs there are.
    pub total: usize,
    /// The strip's width: the shown tabs together. `None` while every tab fits, where the strip
    /// is as wide as its tabs.
    pub width: Option<f32>,
}

impl StripFit {
    pub fn hidden_before(self) -> usize {
        self.first
    }

    pub fn hidden_after(self) -> usize {
        self.total.saturating_sub(self.first + self.shown)
    }

    pub fn first_hidden_after(self) -> Option<usize> {
        (self.hidden_after() > 0).then_some(self.first + self.shown)
    }

    pub fn hidden(self) -> usize {
        self.hidden_before() + self.hidden_after()
    }
}

/// Fits the tabs, whose widths are `widths`, in a bar `bar` wide: all of them when they fit,
/// else whole tabs from `first` in what the bar leaves beside its buttons (`buttons` wide) and
/// the hidden-tabs count. `reveal` is a tab to bring into view. The first tab moves back so
/// that no room at the end stays empty while tabs are hidden before.
pub fn strip_fit(
    widths: &[f32],
    first: usize,
    bar: f32,
    buttons: f32,
    reveal: Option<usize>,
) -> StripFit {
    const SLACK: f32 = 0.5;
    let total = widths.len();
    if total == 0 {
        return StripFit::default();
    }
    let span = |from: usize, to: usize| widths[from..to].iter().sum::<f32>();
    let room = (bar - buttons).max(0.);
    if span(0, total) <= room + SLACK {
        return StripFit {
            first: 0,
            shown: total,
            total,
            width: None,
        };
    }
    let avail = (room - STRIP_CONTROLS).max(0.);
    let mut first = first.min(total - 1);
    if let Some(tab) = reveal.map(|tab| tab.min(total - 1)) {
        first = first.min(tab);
        while first < tab && span(first, tab + 1) > avail + SLACK {
            first += 1;
        }
    }
    while first > 0 && span(first - 1, total) <= avail + SLACK {
        first -= 1;
    }
    let mut shown = 0;
    while first + shown < total && span(first, first + shown + 1) <= avail + SLACK {
        shown += 1;
    }
    // A tab wider than the strip is shown alone, cut at its end.
    let shown = shown.max(1);
    StripFit {
        first,
        shown,
        total,
        width: Some(span(first, first + shown).min(avail)),
    }
}

/// The tooltip of the strip's hidden-tabs button.
pub fn hidden_tabs_tip(fit: StripFit) -> String {
    let (before, after) = (fit.hidden_before(), fit.hidden_after());
    let noun = if fit.hidden() == 1 {
        "tab is"
    } else {
        "tabs are"
    };
    let place = match (before, after) {
        (0, a) => format!("{a} after the last one shown"),
        (b, 0) => format!("{b} before the first one shown"),
        (b, a) => format!("{b} before the first one shown, {a} after the last"),
    };
    format!(
        "{} {noun} out of view ({place}). Show all tabs.",
        fit.hidden()
    )
}

/// The sessions closing the window or quitting would end ([`ends_a_session`]), by kind.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LiveSessions {
    pub shells: usize,
    pub logs: usize,
}

impl LiveSessions {
    pub fn total(self) -> usize {
        self.shells + self.logs
    }

    pub fn is_empty(self) -> bool {
        self.total() == 0
    }

    /// What ending the shells among them leaves, as a sentence after a space; empty without one.
    /// Flint ends its connection only, and cannot see what goes on in the pod.
    pub fn shells_leave(self) -> &'static str {
        match self.shells {
            0 => "",
            1 => " A command still running in the shell may go on in the pod.",
            _ => " Commands still running in the shells may go on in the pods.",
        }
    }

    /// "1 shell", "2 log streams", "1 shell and 3 log streams".
    pub fn described(self) -> String {
        let count = |n: usize, one: &str, many: &str| match n {
            1 => format!("1 {one}"),
            n => format!("{n} {many}"),
        };
        let shells = count(self.shells, "shell", "shells");
        let logs = count(self.logs, "log stream", "log streams");
        match (self.shells, self.logs) {
            (_, 0) => shells,
            (0, _) => logs,
            _ => format!("{shells} and {logs}"),
        }
    }
}

/// What keeps a cluster's port forwards running (`sync_forwards` in flint-core), the first that
/// holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForwardsStay {
    /// They survive a change of cluster.
    KeptWatching,
    /// It is a member of the open set.
    InSet,
    Selected,
    /// Nothing: the next change of cluster ends them.
    Unneeded,
}

/// What a sidebar cluster's badge says of the sessions open on it: the count, and the tooltip
/// that names them ("1 shell and 2 log streams, 1 port forward"). `forwards` are those running
/// and those that failed and are still listed, which it counts apart. `None` with neither.
/// `stay` is what keeps the running ones going.
pub fn live_badge(
    live: LiveSessions,
    (forwards, failed): (usize, usize),
    stay: ForwardsStay,
) -> Option<LiveBadge> {
    let total = live.total() + forwards;
    let failure = match failed {
        0 => None,
        1 => Some("1 port forward failed: see Port Forwards.".to_owned()),
        n => Some(format!("{n} port forwards failed: see Port Forwards.")),
    };
    if total == 0 {
        return failure.map(|tip| LiveBadge {
            label: format!("{failed} failed"),
            tip,
            failed: true,
        });
    }
    let disconnecting = match (live.is_empty(), forwards) {
        (_, 0) => "Disconnecting ends Flint's connections to them.",
        (true, _) => "Disconnecting stops them.",
        (false, _) => {
            "Disconnecting ends Flint's connections to the shells and log streams, and stops the \
             port forwards."
        }
    };
    let ends = match (forwards, stay) {
        (0, _) => disconnecting.to_owned(),
        (_, ForwardsStay::KeptWatching) => format!(
            "{disconnecting} Port forwards go on when another cluster is selected, as this one \
             is kept watching."
        ),
        (_, ForwardsStay::InSet) => format!(
            "{disconnecting} Leaving the set or selecting another cluster stops the port \
             forwards, unless this one is kept watching."
        ),
        (_, ForwardsStay::Selected | ForwardsStay::Unneeded) => format!(
            "{disconnecting} Selecting another cluster stops the port forwards, unless this one \
             is kept watching."
        ),
    };
    let leaves = live.shells_leave();
    let forwards = match forwards {
        0 => None,
        1 => Some("1 port forward".to_owned()),
        n => Some(format!("{n} port forwards")),
    };
    let named = match (live.is_empty(), forwards) {
        (true, Some(forwards)) => forwards,
        (false, Some(forwards)) => format!("{}, {forwards}", live.described()),
        (_, None) => live.described(),
    };
    let mut badge = LiveBadge {
        label: format!("{total} live"),
        tip: format!("{named} open on this cluster. {ends}{leaves}"),
        failed: failure.is_some(),
    };
    if let Some(failure) = failure {
        badge.label.push_str(&format!(", {failed} failed"));
        badge.tip.push_str(&format!(" {failure}"));
    }
    Some(badge)
}

/// A sidebar cluster's badge for the sessions open on it ([`live_badge`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveBadge {
    pub label: String,
    pub tip: String,
    /// A port forward on the cluster failed.
    pub failed: bool,
}

impl std::ops::AddAssign for LiveSessions {
    fn add_assign(&mut self, other: Self) {
        self.shells += other.shells;
        self.logs += other.logs;
    }
}

/// The cluster a tab's session runs on: the kubeconfig context and the API server it pointed at
/// when the tab opened. Like a trusted cluster (ADR-0015), a tab is
/// pinned to both, so a context re-pointed at another server is another cluster: opening the
/// same pod there opens a new tab instead of showing the old server's.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TabCluster {
    pub context: ClusterId,
    /// The server URL without a trailing slash; `None` when the context names no cluster entry.
    pub server: Option<String>,
    /// The context's confirmed definition when the tab opened, as far as its session depends on
    /// it: [`ClusterSummary::definition`] for a shell, [`ClusterSummary::endpoint`] for logs, and
    /// `0` for a tab that depends on neither, such as a comparison. A context moved and put back is another
    /// definition at the same server, so the tab is not reused for it; an edit that keeps the
    /// server keeps the definition.
    ///
    /// [`ClusterSummary::definition`]: flint_core::ClusterSummary::definition
    /// [`ClusterSummary::endpoint`]: flint_core::ClusterSummary::endpoint
    definition: u64,
    /// What the tab's session is bound to beyond that, `0` for none: a problem row's logs are
    /// bound to the connection the row was read on, so they never show in a tab that is not,
    /// nor in one bound to another read.
    bound: u64,
}

impl TabCluster {
    pub fn new(context: impl Into<ClusterId>, server: Option<&str>) -> Self {
        TabCluster {
            context: context.into(),
            server: server.map(normalize_server),
            definition: 0,
            bound: 0,
        }
    }

    /// This tab cluster, its session bound to `binding` too (a hash of what it is bound to).
    pub fn bound_to(mut self, binding: u64) -> Self {
        self.bound = binding;
        self
    }

    /// This tab cluster without what its session is bound to beyond it ([`Self::bound_to`]).
    pub fn unbound(mut self) -> Self {
        self.bound = 0;
        self
    }

    /// This tab cluster, opened on the context's confirmed `definition`.
    pub fn defined_by(mut self, definition: u64) -> Self {
        self.definition = definition;
        self
    }

    /// Whether `other` is this tab cluster but for what the session is bound to.
    pub fn differs_only_in_binding(&self, other: &TabCluster) -> bool {
        self.clone().bound_to(other.bound) == *other
    }

    /// Whether the context, now pointing at `server`, is still this tab's cluster.
    pub fn is_at(&self, server: Option<&str>) -> bool {
        self.server.as_deref() == server.map(normalize_server).as_deref()
    }
}

/// The server of each context whose server the core has confirmed. One that may be a fallback,
/// showing only while a kubeconfig file can't be read, is left out, so its shells keep running.
pub fn confirmed_servers(
    clusters: &[flint_core::ClusterSummary],
) -> HashMap<String, Option<String>> {
    clusters
        .iter()
        .filter(|c| c.confirmed)
        .map(|c| (c.info.name.clone(), c.info.server.clone()))
        .collect()
}

/// What a context's chip says, for every context in kubeconfig: its cluster's name, short (an
/// EKS ARN's cluster name, a GKE context's cluster, else the context middle-cut to
/// [`CHIP_CHARS`]), with what tells it apart added wherever two contexts would read the same:
/// the account or region (EKS), the project or location (GKE), or else the part of the context
/// names that differs. No two contexts get the same chip, so a production shell never reads
/// like a staging one.
pub fn chip_labels(contexts: &[String]) -> HashMap<String, String> {
    let unique: Vec<&String> = {
        let mut seen = HashSet::new();
        contexts.iter().filter(|c| seen.insert(*c)).collect()
    };
    let parts: Vec<(String, Vec<String>)> = unique.iter().map(|c| chip_parts(c)).collect();
    let mut labels: Vec<String> = parts
        .iter()
        .map(|(name, _)| display::middle_truncate(name, CHIP_CHARS))
        .collect();
    for group in collisions(&labels) {
        // The first field (account, project, ...) that tells every one of them apart.
        let fields = parts[group[0]].1.len();
        let field = (0..fields).find(|&f| {
            let values: HashSet<Option<&String>> =
                group.iter().map(|&ix| parts[ix].1.get(f)).collect();
            values.len() == group.len() && values.iter().all(Option::is_some)
        });
        // Of that field, or else of the whole names, the part that differs.
        let names: Vec<&str> = match field {
            Some(f) => group.iter().map(|&ix| parts[ix].1[f].as_str()).collect(),
            None => group.iter().map(|&ix| unique[ix].as_str()).collect(),
        };
        let differs = differing_parts(&names);
        for (n, &ix) in group.iter().enumerate() {
            let extra = &differs[n];
            labels[ix] = format!(
                "{} · {}",
                labels[ix],
                display::middle_truncate(extra, CHIP_EXTRA_CHARS)
            );
        }
    }
    // Whatever still reads the same (parts that differ only past the cut) gets numbered.
    for group in collisions(&labels) {
        for (n, &ix) in group.iter().enumerate().skip(1) {
            labels[ix] = format!("{} #{}", labels[ix], n + 1);
        }
    }
    unique.into_iter().cloned().zip(labels).collect()
}

/// The positions of labels that read the same, in groups of two or more.
fn collisions(labels: &[String]) -> Vec<Vec<usize>> {
    let mut groups: HashMap<&str, Vec<usize>> = HashMap::new();
    for (ix, label) in labels.iter().enumerate() {
        groups.entry(label).or_default().push(ix);
    }
    let mut groups: Vec<Vec<usize>> = groups.into_values().filter(|g| g.len() > 1).collect();
    groups.sort();
    groups
}

/// A context's cluster name and the fields that tell clusters of that name apart, most telling
/// first.
fn chip_parts(context: &str) -> (String, Vec<String>) {
    let eks = context
        .strip_prefix("arn:aws:eks:")
        .or_else(|| context.strip_prefix("arn:aws-cn:eks:"))
        .or_else(|| context.strip_prefix("arn:aws-us-gov:eks:"))
        .and_then(|rest| {
            let mut parts = rest.splitn(3, ':');
            let region = parts.next()?;
            let account = parts.next()?;
            let name = parts.next()?.strip_prefix("cluster/")?;
            (!name.is_empty()).then(|| (name, vec![account.to_owned(), region.to_owned()]))
        });
    if let Some((name, fields)) = eks {
        return (name.to_owned(), fields);
    }
    // gke_<project>_<location>_<cluster>
    let parts: Vec<&str> = context.splitn(4, '_').collect();
    if let ["gke", project, location, name] = parts.as_slice()
        && !name.is_empty()
    {
        return (
            (*name).to_owned(),
            vec![(*project).to_owned(), (*location).to_owned()],
        );
    }
    (context.to_owned(), Vec::new())
}

/// For each name, the part that differs from the others: what is left once the prefix and the
/// suffix they all share are taken off, widened to whole words.
fn differing_parts(names: &[&str]) -> Vec<String> {
    let chars: Vec<Vec<char>> = names.iter().map(|n| n.chars().collect()).collect();
    let shortest = chars.iter().map(Vec::len).min().unwrap_or(0);
    let separator = |c: char| matches!(c, '-' | '_' | ':' | '/' | '.' | '@');
    let mut prefix = (0..shortest)
        .take_while(|&i| chars.iter().all(|c| c[i] == chars[0][i]))
        .count();
    while prefix > 0 && !separator(chars[0][prefix - 1]) {
        prefix -= 1;
    }
    let mut suffix = (0..shortest - prefix)
        .take_while(|&i| {
            chars
                .iter()
                .all(|c| c[c.len() - 1 - i] == chars[0][chars[0].len() - 1 - i])
        })
        .count();
    while suffix > 0 && !separator(chars[0][chars[0].len() - suffix]) {
        suffix -= 1;
    }
    chars
        .iter()
        .map(|c| {
            let part: String = c[prefix..c.len() - suffix].iter().collect();
            let part = part.trim_matches(separator);
            if part.is_empty() {
                "…".to_owned()
            } else {
                part.to_owned()
            }
        })
        .collect()
}

/// What a chip's tooltip says: the full context and its API server.
pub fn chip_tooltip(cluster: &TabCluster) -> String {
    let server = match &cluster.server {
        Some(server) => flint_core::redact::server_origin(server),
        None => "no API server".to_owned(),
    };
    format!("Context {}\nAPI server {server}", cluster.context)
}

/// `https://host:6443/` and `https://host:6443` are the same server.
pub(crate) fn normalize_server(server: &str) -> String {
    server.trim_end_matches('/').to_owned()
}

/// A tab's title as drawn: cut in the middle when long, so both the pod's name and its container
/// stay readable.
pub fn shown_title(title: &str) -> String {
    display::middle_truncate(title, TITLE_CHARS)
}

/// A title with its copy number: `web · app #2` for the second session of the same pod and
/// container (a restarted shell, a reconnected log), so tabs side by side can be told apart. The
/// first copy has no number.
pub fn copy_title(title: &str, copy: u32) -> String {
    if copy > 1 {
        format!("{title} #{copy}")
    } else {
        title.to_owned()
    }
}

/// [`copy_title`] as drawn. A long name is cut in its pod part only: the container, "previous"
/// and the copy number stay, since they are what tell tabs of one pod apart.
pub fn shown_copy_title(title: &str, copy: u32) -> String {
    let shown = match title.find(" · ") {
        Some(at) if title.chars().count() > TITLE_CHARS => {
            let (pod, rest) = title.split_at(at);
            let budget = TITLE_CHARS.saturating_sub(rest.chars().count()).max(8);
            format!("{}{rest}", display::middle_truncate(pod, budget))
        }
        _ => shown_title(title),
    };
    copy_title(&shown, copy)
}

/// What the tab list says of a tab: its kind, title, cluster and status.
pub fn list_label(
    kind: Option<&str>,
    title: &str,
    copy: u32,
    cluster: &str,
    status: &str,
) -> String {
    let title = kind_title(kind, &shown_copy_title(title, copy));
    format!("{title} — {cluster} · {status}")
}

/// What a tab's accessible label says: its kind, full title and cluster.
pub fn full_title(kind: Option<&str>, title: &str, cluster: &TabCluster) -> String {
    let title = kind_title(kind, title);
    format!("{title} on {}", cluster.context)
}

fn kind_title(kind: Option<&str>, title: &str) -> String {
    match kind {
        Some(kind) => format!("{kind}: {title}"),
        None => title.to_owned(),
    }
}

/// Why a shell ended when its context was re-pointed at another server.
pub fn repointed_note(context: &str) -> String {
    format!(
        "The context {context} now points at a different API server, so Flint ended \
         its connection to this shell, which ran on the old one. A command still running in it may \
         go on in the pod. Open a shell again to reach the new server."
    )
}

/// Why Restart Shell refuses a tab opened on server `was` of `context`, which points at `now`
/// instead (`None`: no server). Servers show only their origin (scheme, host and port), and
/// every name is kept on one line, so neither a credential nor a proxy path shows, and a
/// kubeconfig value cannot pass for other text.
pub fn restart_server_changed(context: &str, was: Option<&str>, now: Option<&str>) -> String {
    restart_moved(
        context,
        was,
        now,
        "this shell was opened",
        "Open a new shell from the pod to reach the new server.",
    )
}

/// Why Restart Shell refuses a tab whose context changed since it was opened though it points at
/// the same server `now`: another user, credentials or certificate authority, or moved and back.
pub fn restart_connection_changed(context: &str, now: Option<&str>) -> String {
    connection_changed(
        context,
        now,
        "this shell was opened",
        "Open a new shell from the pod to use the current connection.",
    )
}

/// Why Reconnect refuses a log tab opened on server `was` of `context`, which points at `now`
/// instead: its lines would read as if they went on.
pub fn reconnect_server_changed(context: &str, was: Option<&str>, now: Option<&str>) -> String {
    restart_moved(context, was, now, "these logs were opened", NEW_LOGS)
}

/// [`restart_connection_changed`] for a log tab.
pub fn reconnect_connection_changed(context: &str, now: Option<&str>) -> String {
    connection_changed(context, now, "these logs were opened", NEW_LOGS)
}

/// [`origin_unknown`] for a log tab.
pub fn reconnect_unknown(context: &str) -> String {
    format!("{}. {NEW_LOGS}", origin_unknown(context, "these logs were"))
}

const NEW_LOGS: &str = "Open New Logs reads the current connection in a tab of its own.";

/// Why a session (`what`) does not start again on `context`, whose connection changed though it
/// points at the same server `now`; `open_new` says what to do instead.
fn connection_changed(context: &str, now: Option<&str>, what: &str, open_new: &str) -> String {
    format!(
        "the connection of the context {} changed since {what} (its user, credentials or another \
         part of its definition), even if it still shows {}. {open_new}",
        display::single_line(context),
        server_origin_text(now)
    )
}

/// Why neither starts again when Flint did not know the whole connection the tab was opened on:
/// `what` is "this shell" or "these logs".
pub fn origin_unknown(context: &str, what: &str) -> String {
    format!(
        "Flint does not know which connection of the context {} {what} opened on",
        display::single_line(context)
    )
}

/// Why Restart refuses a port forward started on server `was` of `context`, which points at
/// `now` instead: [`restart_server_changed`] for a forward.
pub fn forward_restart_server_changed(
    context: &str,
    was: Option<&str>,
    now: Option<&str>,
) -> String {
    restart_moved(context, was, now, "this forward was started", FORWARD_AGAIN)
}

/// Why Restart refuses a port forward whose context changed since it started though it points
/// at the same server `now`: moved and back, or another user or credentials, so not what the
/// forward started on.
pub fn forward_restart_context_changed(context: &str, now: Option<&str>) -> String {
    format!(
        "the context {} changed since this forward was started (it was re-pointed, or its user \
         or credentials changed), even if it still shows {}. {FORWARD_AGAIN}",
        display::single_line(context),
        server_origin_text(now)
    )
}

/// Why a chosen command does not run, or run again, on `context`: it is on another connection than
/// the command was confirmed on, though it may point at the same server `now` (another user or
/// credentials, or moved and back).
pub fn command_context_changed(context: &str, now: Option<&str>) -> String {
    format!(
        "the connection of the context {} changed since this command was chosen (it was \
         re-pointed, or its user or credentials changed), even if it still shows {}. Open the \
         shell again from the pod to run it on the current connection.",
        display::single_line(context),
        server_origin_text(now)
    )
}

const FORWARD_AGAIN: &str =
    "Forward the port again from the pod or service to reach the new server.";

/// A server as a refusal names it: its origin only, on one line.
fn server_origin_text(server: Option<&str>) -> String {
    server.map_or("no API server".to_owned(), |s| {
        display::single_line(&flint_core::redact::server_origin(s))
    })
}

/// Why a session (`what`, "this shell was opened") does not start again on `context`, moved
/// from `was` to `now`; `open_new` says what to do instead.
fn restart_moved(
    context: &str,
    was: Option<&str>,
    now: Option<&str>,
    what: &str,
    open_new: &str,
) -> String {
    let context = display::single_line(context);
    let (was, now) = (server_origin_text(was), server_origin_text(now));
    if was == now {
        return format!(
            "the context {context} now points at another API server than {what} on. Both show \
             as {now}: what changed is in a part of the URL Flint hides. {open_new}"
        );
    }
    format!("the context {context} now points at {now}, not {was}, where {what}. {open_new}")
}

#[cfg(test)]
mod tests {
    use super::*;

    // covers UP-41: a server the core has not confirmed may be a fallback, so it is not a reason
    // to end a shell.
    #[test]
    fn only_confirmed_servers_can_end_a_shell() {
        let summary = |name: &str, confirmed| flint_core::ClusterSummary {
            info: flint_core::kubeconfig::ContextInfo {
                name: name.into(),
                cluster: None,
                user: None,
                namespace: None,
                server: Some("https://elsewhere".into()),
                proxy_url: None,
                proxy_source: None,
                source: "/k".into(),
            },
            state: flint_core::ConnectionState::Disconnected,
            generation: 1,
            definition: 1,
            endpoint: 1,
            fingerprint: Some(1),
            write_epoch: 0,
            confirmed,
            provisional: !confirmed,
            paused: false,
        };
        let servers = confirmed_servers(&[summary("sure", true), summary("fallback", false)]);
        assert_eq!(
            servers.get("sure"),
            Some(&Some("https://elsewhere".to_owned()))
        );
        assert!(!servers.contains_key("fallback"));
    }

    // covers UP-42: a tab is pinned to its context and the server it pointed at.
    #[test]
    fn a_tab_cluster_is_its_context_and_server() {
        let tab = TabCluster::new("prod", Some("https://10.0.0.1:6443/"));
        assert_eq!(tab.server.as_deref(), Some("https://10.0.0.1:6443"));
        assert!(tab.is_at(Some("https://10.0.0.1:6443")));
        assert!(tab.is_at(Some("https://10.0.0.1:6443/")));
        assert!(!tab.is_at(Some("https://10.0.0.2:6443")));
        assert!(!tab.is_at(None));
        assert_ne!(tab, TabCluster::new("prod", Some("https://10.0.0.2:6443")));
        assert!(TabCluster::new("x", None).is_at(None));
    }

    // covers UP-42: opening a request again shows its tab while the session lives; an ended
    // or failed one opens a fresh tab (previous logs, read to their end, are shown again).
    #[test]
    fn only_live_tabs_answer_for_their_request() {
        use TabStatus::*;
        for status in [Starting, Live, Partial, Retrying] {
            assert!(reopens(status, false), "{status:?}");
        }
        assert!(!reopens(Ended, false));
        assert!(reopens(Ended, true));
        assert!(!reopens(Failed, false));
        assert!(!reopens(Failed, true));
    }

    // covers UP-42 (#177): closing the window or quitting asks while a shell or a following
    // log tab is at work; ended tabs, failed ones and previous logs end nothing.
    #[test]
    fn only_working_sessions_count_as_live() {
        use TabStatus::*;
        for status in [Starting, Live, Partial, Retrying] {
            assert!(ends_a_session(status, false), "{status:?}");
            assert!(!ends_a_session(status, true), "{status:?} previous logs");
        }
        for status in [Ended, Failed] {
            assert!(!ends_a_session(status, false), "{status:?}");
        }
    }

    #[test]
    fn live_sessions_name_their_kinds() {
        let live = |shells, logs| LiveSessions { shells, logs };
        assert!(live(0, 0).is_empty());
        assert_eq!(live(1, 0).described(), "1 shell");
        assert_eq!(live(2, 0).described(), "2 shells");
        assert_eq!(live(0, 1).described(), "1 log stream");
        assert_eq!(live(1, 3).described(), "1 shell and 3 log streams");
        let mut sum = live(1, 0);
        sum += live(1, 2);
        assert_eq!(sum, live(2, 2));
        assert_eq!(sum.total(), 4);
    }

    // covers UP-42: tabs name their cluster in its short form, and long titles keep both ends.
    #[test]
    fn a_copy_gets_a_number_the_first_does_not() {
        assert_eq!(copy_title("web · app", 1), "web · app");
        assert_eq!(copy_title("web · app", 2), "web · app #2");
        assert_eq!(
            copy_title("web · app (previous)", 3),
            "web · app (previous) #3"
        );
        let long = format!("{} · app", "w".repeat(80));
        let shown = shown_copy_title(&long, 2);
        assert!(shown.ends_with(" · app #2"), "{shown}");
        assert!(shown.chars().count() <= TITLE_CHARS + 3, "{shown}");
    }

    // A long pod name is cut, never its container or "previous": two containers of one pod,
    // each with a copy, all show different text.
    #[test]
    fn a_long_pod_name_keeps_container_previous_and_number() {
        let pod = "checkout-api-7d9f8b6c5d-x2x4k";
        let shown: Vec<String> = [
            ("app", false, 1),
            ("app", true, 2),
            ("sidecar", false, 1),
            ("sidecar", true, 2),
        ]
        .iter()
        .map(|(container, previous, copy)| {
            let mut title = format!("{pod} · {container}");
            if *previous {
                title.push_str(" (previous)");
            }
            shown_copy_title(&title, *copy)
        })
        .collect();
        assert!(shown[1].ends_with(" · app (previous) #2"), "{shown:?}");
        assert!(shown[3].ends_with(" · sidecar (previous) #2"), "{shown:?}");
        let mut unique = shown.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), 4, "{shown:?}");
        let label = list_label(
            Some("Logs"),
            &format!("{pod} · app (previous)"),
            2,
            "dev",
            "Ended",
        );
        assert!(
            label.starts_with("Logs: ch") && label.contains(" · app (previous) #2 — dev"),
            "{label}"
        );
    }

    #[test]
    fn titles_and_labels_stay_short() {
        let long = "checkout-api-7d9f8b6c5d-x2x9z · istio-proxy";
        let shown = shown_title(long);
        assert_eq!(shown.chars().count(), TITLE_CHARS);
        assert!(shown.starts_with("checkout"), "{shown}");
        assert!(shown.ends_with("istio-proxy"), "{shown}");
        assert_eq!(shown_title("web-1 · app"), "web-1 · app");
        assert_eq!(
            list_label(
                Some("Shell"),
                "web-1 · app",
                1,
                "kind-dev",
                TabStatus::Live.word()
            ),
            "Shell: web-1 · app — kind-dev · live"
        );
        assert_eq!(
            full_title(
                Some("Logs"),
                "Deployment/api",
                &TabCluster::new("kind-dev", None)
            ),
            "Logs: Deployment/api on kind-dev"
        );
    }

    fn labels(contexts: &[&str]) -> Vec<String> {
        let owned: Vec<String> = contexts.iter().map(|c| (*c).to_owned()).collect();
        let labels = chip_labels(&owned);
        contexts.iter().map(|c| labels[*c].clone()).collect()
    }

    // covers UP-42: a chip names its cluster briefly, and two contexts never share a chip: the
    // account, the project, or the part of the names that differs tells them apart.
    #[test]
    fn chips_tell_clusters_apart() {
        assert_eq!(
            labels(&[
                "kind-flint-dev",
                "arn:aws:eks:eu-west-1:123456789012:cluster/payments-prod",
            ]),
            ["kind-flint-dev", "payments-prod"],
            "short names as they are; no cluster/ prefix"
        );
        assert_eq!(
            labels(&[
                "arn:aws:eks:eu-west-1:111111111111:cluster/main",
                "arn:aws:eks:eu-west-1:222222222222:cluster/main",
                "arn:aws:eks:us-east-1:111111111111:cluster/other",
            ]),
            ["main · 111111111111", "main · 222222222222", "other"]
        );
        assert_eq!(
            labels(&[
                "arn:aws:eks:eu-west-1:111111111111:cluster/main",
                "arn:aws:eks:us-east-1:111111111111:cluster/main",
            ]),
            ["main · eu-west", "main · us-east"],
            "same account: the region"
        );
        assert_eq!(
            labels(&[
                "gke_acme-platform-prod_europe-west1-b_core",
                "gke_acme-platform-dev_europe-west1-b_core",
            ]),
            ["core · prod", "core · dev"]
        );
        // Plain names cut alike: the differing word is added.
        assert_eq!(
            labels(&[
                "team-payments-production-eu-cluster",
                "team-payments-staging-eu-cluster",
            ]),
            [
                "team-pa…-cluster · production",
                "team-pa…-cluster · staging"
            ]
        );
        // Contexts that only differ past every cut still get distinct chips.
        let same = labels(&[
            "gke_a_b_c",
            "gke_a_b_c",
            "x-very-long-shared-prefix-aaaaaaaaaaaaaaaaaaaaaaaa1-tail-tail-tail",
            "x-very-long-shared-prefix-aaaaaaaaaaaaaaaaaaaaaaaa2-tail-tail-tail",
        ]);
        assert_eq!(same[0], same[1], "one context listed twice is one chip");
        assert_ne!(same[2], same[3]);
        assert_eq!(
            chip_tooltip(&TabCluster::new("prod", Some("https://u:p@10.0.0.1:6443"))),
            "Context prod\nAPI server https://10.0.0.1:6443"
        );
        assert_eq!(
            chip_tooltip(&TabCluster::new(
                "prod",
                Some("https://10.0.0.1:6443/k8s/c-1?x=1")
            )),
            "Context prod\nAPI server https://10.0.0.1:6443"
        );
    }

    #[test]
    fn revealing_a_wider_tab_keeps_as_many_previous_tabs_as_fit() {
        use super::{BAR_BUTTONS, STRIP_CONTROLS, strip_fit};
        let bar = 380. + STRIP_CONTROLS + BAR_BUTTONS;
        let widths = [120., 120., 120., 160.];
        let fit = strip_fit(&widths, 0, bar, BAR_BUTTONS, None);
        let reveal = fit.first_hidden_after();
        let next = strip_fit(&widths, fit.first, bar, BAR_BUTTONS, reveal);
        assert_eq!((next.first, next.shown), (2, 2));
        assert_eq!(next.first_hidden_after(), None);
    }

    // covers #270: the strip shows whole tabs from the first shown, fills what room it has, and
    // brings a tab into view on request.
    #[test]
    fn the_strip_fits_whole_tabs() {
        use super::{BAR_BUTTONS, STRIP_CONTROLS, strip_fit as fit_in};
        let strip_fit =
            |widths: &[f32], first, bar, reveal| fit_in(widths, first, bar, BAR_BUTTONS, reveal);
        let widths = [100.; 8];
        // Everything fits: no controls, no width.
        let all = strip_fit(&widths, 0, 800. + BAR_BUTTONS, None);
        assert_eq!(
            (all.first, all.shown, all.width, all.hidden()),
            (0, 8, None, 0)
        );
        // 450 left for tabs after the controls: four whole tabs, never a fifth cut.
        let bar = 450. + STRIP_CONTROLS + BAR_BUTTONS;
        let fit = strip_fit(&widths, 0, bar, None);
        assert_eq!((fit.first, fit.shown, fit.width), (0, 4, Some(400.)));
        assert_eq!((fit.hidden_before(), fit.hidden_after()), (0, 4));
        // Scrolled by two tabs.
        let fit = strip_fit(&widths, 2, bar, None);
        assert_eq!((fit.first, fit.shown), (2, 4));
        assert_eq!((fit.hidden_before(), fit.hidden_after()), (2, 2));
        // Scrolled past the end, it stops where the last tab ends the strip.
        let fit = strip_fit(&widths, 7, bar, None);
        assert_eq!((fit.first, fit.shown, fit.hidden_after()), (4, 4, 0));
        // A tab to reveal: before the first shown, and past the last.
        assert_eq!(strip_fit(&widths, 3, bar, Some(1)).first, 1);
        assert_eq!(strip_fit(&widths, 0, bar, Some(5)).first, 2);
        assert_eq!(strip_fit(&widths, 0, bar, Some(2)).first, 0);
        // Tabs of different widths: whole ones only.
        let mixed = [150., 90., 210., 120., 80.];
        let fit = strip_fit(&mixed, 0, 400. + STRIP_CONTROLS + BAR_BUTTONS, None);
        assert_eq!((fit.shown, fit.width), (2, Some(240.)));
        // A tab wider than the strip is shown alone.
        let fit = strip_fit(&[900., 100.], 0, 300. + STRIP_CONTROLS + BAR_BUTTONS, None);
        assert_eq!((fit.first, fit.shown, fit.width), (0, 1, Some(300.)));
        // No tabs, no fit.
        assert_eq!(strip_fit(&[], 3, 500., Some(1)).shown, 0);
        // The buttons that end the bar take the room they measure, not a fixed one.
        let wide = fit_in(&widths, 0, bar, BAR_BUTTONS + 100., None);
        assert_eq!((wide.shown, wide.width), (3, Some(300.)));
    }

    // covers #270: the hidden-tabs tip says how many and on which side.
    #[test]
    fn the_hidden_tabs_tip_names_the_sides() {
        use super::{StripFit, hidden_tabs_tip};
        let fit = |first, shown, total| StripFit {
            first,
            shown,
            total,
            width: Some(0.),
        };
        assert_eq!(
            hidden_tabs_tip(fit(0, 4, 5)),
            "1 tab is out of view (1 after the last one shown). Show all tabs."
        );
        assert!(hidden_tabs_tip(fit(3, 2, 5)).contains("3 before the first one shown"));
        assert!(hidden_tabs_tip(fit(1, 2, 6)).contains("1 before the first one shown, 3 after"));
    }

    // covers #270: a cluster's badge counts the sessions open on it and names them.
    #[test]
    fn a_cluster_badge_counts_its_sessions() {
        use super::{ForwardsStay, LiveBadge, live_badge};
        assert_eq!(
            live_badge(LiveSessions::default(), (0, 0), ForwardsStay::Selected),
            None
        );
        let LiveBadge { label, tip, failed } = live_badge(
            LiveSessions { shells: 1, logs: 2 },
            (1, 0),
            ForwardsStay::Selected,
        )
        .unwrap();
        assert!(!failed);
        assert_eq!(label, "4 live");
        assert!(
            tip.starts_with("1 shell and 2 log streams, 1 port forward open"),
            "{tip}"
        );
        assert!(tip.contains("and stops the port forwards"), "{tip}");
        let LiveBadge { label, tip, .. } =
            live_badge(LiveSessions::default(), (3, 0), ForwardsStay::KeptWatching).unwrap();
        assert_eq!(label, "3 live");
        assert!(tip.starts_with("3 port forwards open"), "{tip}");
        let LiveBadge { tip, .. } = live_badge(
            LiveSessions { shells: 1, logs: 0 },
            (0, 0),
            ForwardsStay::Selected,
        )
        .unwrap();
        assert!(
            tip.ends_with(
                "Disconnecting ends Flint's connections to them. A command still running in the \
                 shell may go on in the pod."
            ),
            "{tip}"
        );
    }

    // covers UP-24, UP-70: the tooltip says what ends the forwards where they are now, and always
    // that disconnecting does.
    #[test]
    fn the_badge_says_what_ends_a_clusters_forwards() {
        use super::{ForwardsStay, live_badge};
        for (stay, says) in [
            (
                ForwardsStay::KeptWatching,
                "Port forwards go on when another cluster is selected",
            ),
            (
                ForwardsStay::InSet,
                "Leaving the set or selecting another cluster stops the port forwards, unless",
            ),
            (
                ForwardsStay::Selected,
                "Selecting another cluster stops the port forwards, unless",
            ),
        ] {
            let tip = live_badge(LiveSessions::default(), (1, 0), stay)
                .unwrap()
                .tip;
            assert!(tip.contains("Disconnecting stops them."), "{tip}");
            assert!(tip.contains(says), "{stay:?}: {tip}");
        }
    }

    // covers UP-70: the badge counts a failed forward, which is not live, also when it is all
    // there is.
    #[test]
    fn a_cluster_badge_counts_failed_forwards_apart() {
        use super::{ForwardsStay, live_badge};
        let badge = live_badge(LiveSessions::default(), (2, 1), ForwardsStay::Selected).unwrap();
        assert_eq!(badge.label, "2 live, 1 failed");
        assert!(badge.failed);
        assert!(badge.tip.starts_with("2 port forwards open"), "{badge:?}");
        assert!(badge.tip.contains("1 port forward failed"), "{badge:?}");
        let badge = live_badge(LiveSessions::default(), (0, 2), ForwardsStay::Selected).unwrap();
        assert_eq!(badge.label, "2 failed");
        assert_eq!(badge.tip, "2 port forwards failed: see Port Forwards.");
    }

    // covers UP-41: Restart Shell names both servers when the context moved, credentials left
    // out.
    #[test]
    fn a_moved_context_refusal_names_both_servers() {
        assert_eq!(
            restart_server_changed(
                "prod",
                Some("https://10.0.0.1:6443/"),
                Some("https://admin:pw@10.0.0.9:6443")
            ),
            "the context prod now points at https://10.0.0.9:6443, not https://10.0.0.1:6443, \
             where this shell was opened. Open a new shell from the pod to reach the new server."
        );
        assert!(
            restart_server_changed("prod", Some("https://a"), None)
                .starts_with("the context prod now points at no API server, not https://a,")
        );
        // Proxy paths stay hidden; servers that differ only there say so.
        let same = restart_server_changed(
            "prod\u{202e}x",
            Some("https://proxy:443/k8s/clusters/a"),
            Some("https://proxy:443/k8s/clusters/b"),
        );
        assert!(!same.contains("clusters/"), "{same}");
        assert!(
            same.starts_with(
                "the context prod\\u{202e}x now points at another API server than this shell was \
                 opened on. Both show as https://proxy"
            ),
            "{same}"
        );

        // A forward says the same of itself, and tells a move back apart.
        assert_eq!(
            forward_restart_server_changed(
                "prod",
                Some("https://10.0.0.1:6443"),
                Some("https://u:pw@10.0.0.9:6443/x")
            ),
            "the context prod now points at https://10.0.0.9:6443, not https://10.0.0.1:6443, \
             where this forward was started. Forward the port again from the pod or service to \
             reach the new server."
        );
        assert_eq!(
            forward_restart_context_changed("prod", Some("https://u:pw@10.0.0.1:6443")),
            "the context prod changed since this forward was started (it was re-pointed, or its \
             user or credentials changed), even if it still shows https://10.0.0.1:6443. \
             Forward the port again from the pod or service to reach the new server."
        );
    }

    // covers UP-41: a moved context says what ended, Flint's connection, and what may go on.
    #[test]
    fn a_repointed_shell_says_that_its_connection_ended() {
        assert_eq!(
            super::repointed_note("prod"),
            "The context prod now points at a different API server, so Flint ended its connection \
             to this shell, which ran on the old one. A command still running in it may go on in \
             the pod. Open a shell again to reach the new server."
        );
    }
}
