//! Home's "Since you last looked" strip (#1307): new and resolved incidents per cluster since
//! the window was last focused (or the app last ran), read from the alert inbox's incident
//! history.
//!
//! Read-only display: each entry links to its alert ([`OpenAlert`]), to its recording when one
//! exists ([`OpenRecording`]), and acknowledges through the existing inbox acknowledge
//! ([`AcknowledgeAlert`] / [`AcknowledgeAlerts`]). Acknowledge All says how many incidents it
//! covers, and a line under it how many of those are not on screen. Hidden when there is nothing
//! new.
//!
//! Each cluster is one line of counts ("homelab 19 new, 1 resolved") until it is expanded
//! ([`ToggleSinceLastLookedCluster`]), so a busy night never pushes Home's problem list below the
//! fold; an expanded cluster shows its newest few incidents, and at most a few clusters are
//! listed. "Earlier run" is said once in the header when every incident is from an earlier run,
//! and on a row only when it differs from the others.

use std::collections::{HashMap, HashSet};

use flint_core::alerts::{AlertEvent, AlertSubject};
use flint_core::problems::ProblemSeverity;
use flint_core::recordings::{RecordingId, RecordingSummary, RecordingTarget};
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Icon, IconName, Sizable as _, Theme, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use jiff::Timestamp;

use super::alert_center::inbox::ShowClusterAlerts;
use super::alert_center::{
    AcknowledgeAlert, AcknowledgeAlerts, OpenAlert, RecentAlert, ShowAlerts,
};
use super::registry::{self, OpenRecording, ToggleSinceLastLookedCluster};
use super::tooltip_text::cap_width;
use crate::notifications::{clean, clean_line};

/// Label for fleet-wide summaries, matching the alert inbox.
const FLEET_LABEL: &str = "Several clusters";

/// Most incident rows drawn per expanded cluster before "+ N more in Alerts".
const MAX_PER_CLUSTER_SHOWN: usize = 5;

/// Most cluster lines drawn before "+ N more clusters in Alerts".
const MAX_CLUSTERS_SHOWN: usize = 6;

/// The key of the fleet-wide group, for [`ToggleSinceLastLookedCluster`].
pub(super) const FLEET_KEY: &str = "*";

/// How long after an incident a matching recording may have started (an automatic recording can
/// begin on the next telemetry pass).
const RECORDING_START_GRACE_MS: i64 = 5 * 60 * 1000;

/// How long before an incident a matching recording may have ended (a resolved alert fires after
/// the engine's cooldown).
const RECORDING_END_GRACE_MS: i64 = 15 * 60 * 1000;

/// Urgency of an incident in the strip, most urgent first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum IncidentKind {
    Critical,
    Warning,
    Resolved,
}

impl IncidentKind {
    fn of(event: &AlertEvent) -> Self {
        let severity = |s| match s {
            ProblemSeverity::Critical => Self::Critical,
            ProblemSeverity::Warning => Self::Warning,
        };
        match event {
            AlertEvent::Raised(alert) => severity(alert.severity()),
            AlertEvent::ClusterUnavailable { .. } => Self::Warning,
            AlertEvent::Summary(s) if s.new > 0 || s.untracked > 0 => {
                s.highest.map_or(Self::Warning, severity)
            }
            AlertEvent::FleetSummary(s) if s.new > 0 || s.untracked > 0 => {
                s.highest.map_or(Self::Warning, severity)
            }
            AlertEvent::Summary(_)
            | AlertEvent::FleetSummary(_)
            | AlertEvent::Resolved(_)
            | AlertEvent::ClusterAvailable { .. } => Self::Resolved,
        }
    }
}

/// Returns `(new, resolved)` incident counts represented by `event`.
fn event_counts(event: &AlertEvent) -> (usize, usize) {
    match event {
        AlertEvent::Raised(_) | AlertEvent::ClusterUnavailable { .. } => (1, 0),
        AlertEvent::Resolved(_) | AlertEvent::ClusterAvailable { .. } => (0, 1),
        AlertEvent::Summary(s) => (
            s.new.saturating_add(s.untracked) as usize,
            s.resolved as usize,
        ),
        AlertEvent::FleetSummary(s) => (
            s.new.saturating_add(s.untracked) as usize,
            s.resolved as usize,
        ),
    }
}

/// One incident shown in the "Since you last looked" strip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct StripIncident {
    /// The inbox tag, for [`OpenAlert`] and [`AcknowledgeAlert`].
    pub tag: String,
    /// Short summary text of the incident.
    pub text: String,
    pub kind: IncidentKind,
    /// Formatted timestamp.
    pub when: String,
    pub at_ms: i64,
    pub earlier_run: bool,
    /// Matching recording in the local store, when one exists.
    pub recording: Option<RecordingId>,
}

/// One cluster's incidents since last looked, newest first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ClusterIncidents {
    /// The cluster's context name, or [`FLEET_KEY`] for fleet summaries: what
    /// [`ToggleSinceLastLookedCluster`] names.
    pub key: String,
    /// Display name of the cluster (or `"Several clusters"` for fleet summaries).
    pub cluster: String,
    /// Its incident rows are shown, not only its counts.
    pub expanded: bool,
    pub new_count: usize,
    pub resolved_count: usize,
    pub incidents: Vec<StripIncident>,
}

impl ClusterIncidents {
    fn urgency(&self) -> IncidentKind {
        self.incidents
            .iter()
            .map(|i| i.kind)
            .min()
            .unwrap_or(IncidentKind::Resolved)
    }
}

/// What happened since the user last looked. `None` hides the strip.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct SinceLastLooked {
    pub since: Option<Timestamp>,
    pub since_label: Option<String>,
    pub clusters: Vec<ClusterIncidents>,
    pub total_new: usize,
    pub total_resolved: usize,
    /// Every incident is from an earlier run of the app: the header says so once, and no row.
    pub all_earlier_run: bool,
}

impl SinceLastLooked {
    pub(super) fn heading(&self) -> String {
        let counts = format_counts(self.total_new, self.total_resolved);
        match &self.since_label {
            Some(since) => format!("Since you last looked ({since}): {counts}"),
            None => format!("Since you last looked: {counts}"),
        }
    }

    /// Expands the clusters whose keys `expanded` holds, folding the others.
    pub(super) fn expand(mut self, expanded: impl Fn(&str) -> bool) -> Self {
        for cluster in &mut self.clusters {
            cluster.expanded = expanded(&cluster.key);
        }
        self
    }

    /// What a row says about when: its time, after "Earlier run" only when not every row is
    /// from an earlier run (the header says that once).
    pub(super) fn when(&self, incident: &StripIncident) -> String {
        if incident.earlier_run && !self.all_earlier_run {
            format!("Earlier run · {}", incident.when)
        } else {
            incident.when.clone()
        }
    }

    /// Tags of every incident covered by this strip (across all clusters, including entries past
    /// [`MAX_PER_CLUSTER_SHOWN`]).
    pub(super) fn tags(&self) -> Vec<String> {
        self.clusters
            .iter()
            .flat_map(|cluster| cluster.incidents.iter().map(|i| i.tag.clone()))
            .collect()
    }

    /// How many incidents have no row on screen, in a folded cluster or past the most shown, and
    /// how many of those are critical.
    fn not_shown(&self) -> (usize, usize) {
        let hidden = self.clusters.iter().enumerate().flat_map(|(at, cluster)| {
            let shown = if at < MAX_CLUSTERS_SHOWN && cluster.expanded {
                MAX_PER_CLUSTER_SHOWN
            } else {
                0
            };
            cluster.incidents.iter().skip(shown)
        });
        hidden.fold((0, 0), |(all, critical), incident| {
            let is_critical = incident.kind == IncidentKind::Critical;
            (all + 1, critical + usize::from(is_critical))
        })
    }

    /// What Acknowledge All covers beyond the rows on screen, if anything.
    pub(super) fn not_shown_text(&self) -> Option<String> {
        let (all, critical) = self.not_shown();
        let noun = if all == 1 { "incident" } else { "incidents" };
        let verb = if all == 1 { "is" } else { "are" };
        match (all, critical) {
            (0, _) => None,
            (all, 0) => Some(format!("{all} {noun} {verb} not shown here.")),
            (all, critical) => Some(format!(
                "{all} {noun} {verb} not shown here, {critical} of them critical."
            )),
        }
    }
}

/// How many raises and recoveries that only a summary told have entries of their own, by cluster:
/// a summary counts them too, and each counts once.
struct OwnEntries<'a>(HashMap<&'a str, (usize, usize)>);

impl<'a> OwnEntries<'a> {
    fn of(recent: &[&'a RecentAlert]) -> Self {
        let mut own: HashMap<&str, (usize, usize)> = HashMap::new();
        for alert in recent.iter().filter(|alert| alert.in_summary) {
            let of = own.entry(&alert.notification.cluster).or_default();
            match alert.event {
                AlertEvent::Resolved(_) => of.1 += 1,
                _ => of.0 += 1,
            }
        }
        Self(own)
    }

    /// Takes as many as `summary` tells of from those of its clusters. A summary of an earlier
    /// version, whose recoveries have no entries, keeps its own count.
    fn take(&mut self, summary: &RecentAlert, new: usize, resolved: usize) -> (usize, usize) {
        let several = match summary.event {
            AlertEvent::Summary(_) => false,
            AlertEvent::FleetSummary(_) => true,
            // Any other entry is one of those counted here.
            _ => return (0, 0),
        };
        let mut left = (new, resolved);
        let cluster = &*summary.notification.cluster;
        for (_, own) in (self.0.iter_mut()).filter(|(of, _)| several || **of == cluster) {
            let taken = (own.0.min(left.0), own.1.min(left.1));
            *own = (own.0 - taken.0, own.1 - taken.1);
            left = (left.0 - taken.0, left.1 - taken.1);
        }
        (new - left.0, resolved - left.1)
    }
}

/// Builds the strip summary from `recent` (newest first). Returns `None` when there are no
/// unacknowledged, unsnoozed incidents since `since`.
pub(super) fn build<'a>(
    recent: impl IntoIterator<Item = &'a RecentAlert>,
    since: Option<Timestamp>,
    recordings: &[RecordingSummary],
    cluster_label: impl Fn(&str) -> String,
    now: Timestamp,
    zone: &jiff::tz::TimeZone,
) -> Option<SinceLastLooked> {
    let mut groups: Vec<(Option<String>, ClusterIncidents)> = Vec::new();
    let mut total_new = 0usize;
    let mut total_resolved = 0usize;

    let recent: Vec<&RecentAlert> = recent
        .into_iter()
        .filter(|alert| {
            !alert.acknowledged
                && !alert.suppressed
                && alert.snoozed_until.is_none()
                && since.is_none_or(|cutoff| alert.at >= cutoff)
        })
        .collect();
    // What summaries tell of that has an entry of its own here.
    let mut own = OwnEntries::of(&recent);
    // Each recovery counts once, however many entries tell of it.
    let mut counted = HashSet::new();
    for alert in recent {
        // A problem that recovered is no news to act on: it counts as resolved.
        let recovered = alert.recovered_at();
        let kind = match recovered {
            Some(_) => IncidentKind::Resolved,
            None => IncidentKind::of(&alert.event),
        };
        let (new_count, resolved_count) = match alert.recovery() {
            Some(recovery) => (0, usize::from(counted.insert(recovery))),
            None => {
                let (new, resolved) = event_counts(&alert.event);
                // An entry of its own already counts what is left out here.
                let (own_new, own_resolved) = own.take(alert, new, resolved);
                (new - own_new, resolved - own_resolved)
            }
        };
        total_new += new_count;
        total_resolved += resolved_count;

        let key = if matches!(alert.event, AlertEvent::FleetSummary(_)) {
            None
        } else {
            Some(alert.notification.cluster.to_string())
        };
        let incident = StripIncident {
            tag: alert.notification.tag.clone(),
            text: match recovered {
                Some(at) => format!(
                    "{} {}: {}",
                    if alert.is_outage() {
                        "Over since"
                    } else {
                        "Recovered at"
                    },
                    format_time(at, now, zone),
                    incident_text(alert)
                ),
                None => incident_text(alert),
            },
            kind,
            at_ms: alert.at.as_millisecond(),
            when: format_time(alert.at, now, zone),
            earlier_run: alert.earlier_run,
            recording: matching_recording(alert, recordings),
        };

        if let Some((_, group)) = groups.iter_mut().find(|(k, _)| *k == key) {
            group.new_count += new_count;
            group.resolved_count += resolved_count;
            group.incidents.push(incident);
        } else {
            let cluster = match &key {
                Some(context) => cluster_label(context),
                None => FLEET_LABEL.to_owned(),
            };
            groups.push((
                key.clone(),
                ClusterIncidents {
                    key: key.unwrap_or_else(|| FLEET_KEY.to_owned()),
                    cluster,
                    expanded: false,
                    new_count,
                    resolved_count,
                    incidents: vec![incident],
                },
            ));
        }
    }

    if groups.is_empty() {
        return None;
    }

    let mut clusters: Vec<ClusterIncidents> = groups.into_iter().map(|(_, g)| g).collect();
    let all_earlier_run = clusters
        .iter()
        .flat_map(|c| &c.incidents)
        .all(|i| i.earlier_run);
    // Stable: clusters of the same urgency keep the order of their newest incident.
    clusters.sort_by_key(ClusterIncidents::urgency);

    Some(SinceLastLooked {
        since,
        since_label: since.map(|at| format_time(at, now, zone)),
        clusters,
        total_new,
        total_resolved,
        all_earlier_run,
    })
}

/// Finds the newest recording in `recordings` (newest first) that matches `alert`'s cluster,
/// namespace, target, and time window.
pub(super) fn matching_recording(
    alert: &RecentAlert,
    recordings: &[RecordingSummary],
) -> Option<RecordingId> {
    let at_ms = alert.at.as_millisecond();
    matching_subject(
        alert_subject(&alert.event)?,
        &alert.notification.cluster,
        alert.server(),
        recordings,
        |rec| {
            rec.started_ms <= at_ms.saturating_add(RECORDING_START_GRACE_MS)
                && rec
                    .ended_ms
                    .is_none_or(|end| end >= at_ms.saturating_sub(RECORDING_END_GRACE_MS))
        },
    )
    .map(|rec| rec.id)
}

/// A live problem can be recorded at any point after it began. With no start known, nothing says
/// an ended recording covers it: only one still running does.
pub(super) fn problem_recording(
    subject: &AlertSubject,
    cluster: &str,
    server: Option<&str>,
    since_ms: Option<i64>,
    recordings: &[RecordingSummary],
) -> Option<OpenRecording> {
    let rec = matching_subject(subject, cluster, server, recordings, |rec| {
        rec.ended_ms
            .is_none_or(|end| since_ms.is_some_and(|start| end >= start))
    })?;
    Some(OpenRecording {
        id: rec.id.0,
        at_ms: since_ms.map(|start| start.max(rec.started_ms)),
    })
}

/// The newest recording of `subject` on `cluster` at `server` in the time `matches_time` allows.
/// A context can be re-pointed, so a recording or a subject whose server is unknown never matches.
fn matching_subject<'a>(
    subject: &AlertSubject,
    cluster: &str,
    server: Option<&str>,
    recordings: &'a [RecordingSummary],
    matches_time: impl Fn(&RecordingSummary) -> bool,
) -> Option<&'a RecordingSummary> {
    let (namespace, target) = subject_target(subject)?;
    let server = server?;

    recordings.iter().find(|rec| {
        rec.context == cluster
            && rec.server.as_deref() == Some(server)
            && rec.namespace == namespace
            && rec.target == target
            && (rec.ended_ms.is_some() || !rec.abandoned)
            && matches_time(rec)
    })
}

fn alert_subject(event: &AlertEvent) -> Option<&AlertSubject> {
    let alert = match event {
        AlertEvent::Raised(alert) | AlertEvent::Resolved(alert) => alert,
        AlertEvent::Summary(_)
        | AlertEvent::FleetSummary(_)
        | AlertEvent::ClusterUnavailable { .. }
        | AlertEvent::ClusterAvailable { .. } => return None,
    };
    Some(&alert.key.subject)
}

fn subject_target(subject: &AlertSubject) -> Option<(&str, RecordingTarget)> {
    match subject {
        AlertSubject::Workload { namespace, owner } => Some((
            namespace.as_str(),
            RecordingTarget::Workload {
                kind: owner.kind.clone(),
                name: owner.name.clone(),
            },
        )),
        AlertSubject::Pod { namespace, name } => Some((
            namespace.as_str(),
            RecordingTarget::Pod { name: name.clone() },
        )),
        AlertSubject::Job { namespace, name } => Some((
            namespace.as_str(),
            RecordingTarget::Workload {
                kind: "Job".to_owned(),
                name: name.clone(),
            },
        )),
        AlertSubject::Node { .. }
        | AlertSubject::Scaler { .. }
        | AlertSubject::ExternalSecrets { .. }
        | AlertSubject::GitOps { .. }
        | AlertSubject::HelmRelease { .. } => None,
    }
}

fn incident_text(alert: &RecentAlert) -> String {
    let body = clean_line(&alert.notification.body);
    if body.is_empty() {
        clean(&alert.notification.title)
    } else {
        body
    }
}

fn format_counts(new: usize, resolved: usize) -> String {
    match (new, resolved) {
        (n, 0) => format!("{n} new"),
        (0, r) => format!("{r} resolved"),
        (n, r) => format!("{n} new, {r} resolved"),
    }
}

fn format_time(at: Timestamp, now: Timestamp, zone: &jiff::tz::TimeZone) -> String {
    let (at, now) = (at.to_zoned(zone.clone()), now.to_zoned(zone.clone()));
    let format = if at.date() == now.date() {
        "%H:%M"
    } else if at.year() == now.year() {
        "%b %-d, %H:%M"
    } else {
        "%b %-d %Y, %H:%M"
    };
    at.strftime(format).to_string()
}

/// Draws the "Since you last looked" strip. Fits above both Cards and Compact table layouts.
pub(super) fn render(summary: &SinceLastLooked, theme: &Theme) -> impl IntoElement {
    let heading = summary.heading();
    let counts = format_counts(summary.total_new, summary.total_resolved);
    let mut header_title = match &summary.since_label {
        Some(since) => format!("SINCE YOU LAST LOOKED · since {since}"),
        None => "SINCE YOU LAST LOOKED".to_owned(),
    };
    if summary.all_earlier_run {
        header_title.push_str(" · earlier run");
    }
    let (tags, not_shown) = (summary.tags(), summary.not_shown_text());
    let more_clusters = summary.clusters.len().saturating_sub(MAX_CLUSTERS_SHOWN);

    v_flex()
        .id("home-since-last-looked")
        .aria_label(heading)
        .w_full()
        .p_3()
        .gap_2()
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.border)
        .bg(theme.secondary)
        .child(
            h_flex()
                .w_full()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    h_flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.muted_foreground)
                                .child(header_title),
                        )
                        .child(
                            div()
                                .id("home-since-counts")
                                .aria_label(counts.clone())
                                .text_xs()
                                .text_color(theme.foreground)
                                .child(counts)
                                .test_support(),
                        ),
                )
                .child(
                    Button::new("home-since-acknowledge-all")
                        .xsmall()
                        .ghost()
                        .label(format!("Acknowledge All {}", tags.len()))
                        .accessibility_label(format!(
                            "Acknowledge all {} incidents since you last looked",
                            tags.len()
                        ))
                        .tooltip(match &not_shown {
                            Some(hidden) => format!(
                                "Acknowledge every incident since you last looked. {hidden}"
                            ),
                            None => "Acknowledge every incident since you last looked.".to_owned(),
                        })
                        .on_click(registry::on_click(AcknowledgeAlerts { tags })),
                ),
        )
        .when_some(not_shown, |el, text| {
            el.child(
                div()
                    .id("home-since-not-shown")
                    .aria_label(text.clone())
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(text)
                    .test_support(),
            )
        })
        .child(
            v_flex().gap_1().children(
                summary
                    .clusters
                    .iter()
                    .take(MAX_CLUSTERS_SHOWN)
                    .map(|cluster| render_cluster(summary, cluster, theme)),
            ),
        )
        .when(more_clusters > 0, |el| {
            el.child(
                h_flex().child(
                    Button::new("home-since-more-clusters")
                        .xsmall()
                        .link()
                        .tab_stop(true)
                        .label(format!(
                            "+{more_clusters} more {} in Alerts",
                            if more_clusters == 1 {
                                "cluster"
                            } else {
                                "clusters"
                            }
                        ))
                        .on_click(registry::on_click(ShowAlerts)),
                ),
            )
        })
        .test_support()
}

/// A cluster's line of counts, a press on which shows or hides its incident rows, and those rows
/// when it is expanded.
fn render_cluster(
    summary: &SinceLastLooked,
    cluster: &ClusterIncidents,
    theme: &Theme,
) -> impl IntoElement {
    let counts = format_counts(cluster.new_count, cluster.resolved_count);
    let extra = cluster
        .incidents
        .len()
        .saturating_sub(MAX_PER_CLUSTER_SHOWN);
    let key = &cluster.key;
    let (verb, icon) = if cluster.expanded {
        ("Hide", IconName::ChevronDown)
    } else {
        ("Show", IconName::ChevronRight)
    };
    let label = format!("{} {counts}", cluster.cluster);
    v_flex()
        .gap_1()
        .child(
            h_flex()
                .id(SharedString::from(format!("home-since-cluster-{key}")))
                .aria_label(label)
                .w_full()
                .items_center()
                .gap_2()
                // A button, so the keyboard reaches it: Tab stops on it and Enter or Space
                // shows or hides the cluster's incidents.
                .child(
                    Button::new(SharedString::from(format!("home-since-toggle-{key}")))
                        .xsmall()
                        .ghost()
                        .icon(Icon::new(icon))
                        .label(cluster.cluster.clone())
                        .tab_stop(true)
                        .accessibility_label(format!(
                            "{verb} incidents of {}: {counts}",
                            cluster.cluster
                        ))
                        .tooltip(format!("{verb} this cluster's incidents."))
                        .on_click(registry::on_click(ToggleSinceLastLookedCluster {
                            cluster: key.clone(),
                        })),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(counts.clone()),
                )
                .test_support(),
        )
        .when(cluster.expanded, |el| {
            el.children(
                cluster
                    .incidents
                    .iter()
                    .take(MAX_PER_CLUSTER_SHOWN)
                    .map(|incident| render_incident(summary, incident, theme)),
            )
        })
        .when(cluster.expanded && extra > 0, |el| {
            el.child(
                h_flex().pl_3().child(
                    Button::new(SharedString::from(format!("home-since-more-{key}")))
                        .xsmall()
                        .link()
                        .tab_stop(true)
                        .label(format!("+{extra} more in Alerts"))
                        .accessibility_label(format!(
                            "Show {extra} more incidents of {} in Alerts",
                            cluster.cluster
                        ))
                        .on_click(registry::on_click(ShowClusterAlerts {
                            cluster: key.clone(),
                        })),
                ),
            )
        })
}

fn render_incident(
    summary: &SinceLastLooked,
    incident: &StripIncident,
    theme: &Theme,
) -> impl IntoElement {
    let dot_color = match incident.kind {
        IncidentKind::Critical => theme.danger,
        IncidentKind::Warning => theme.warning,
        IncidentKind::Resolved => theme.success,
    };
    let tag = &incident.tag;
    let tip = incident.text.clone();
    let when = summary.when(incident);
    let label = format!("{} ({when})", incident.text);

    h_flex()
        .id(SharedString::from(format!("home-since-row-{tag}")))
        .aria_label(label)
        .w_full()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap_2()
        .pl_2()
        .child(
            h_flex()
                .flex_1()
                .min_w(px(180.))
                .items_center()
                .gap_2()
                .child(super::theme::status_dot(dot_color, true))
                .child(
                    div()
                        .id(SharedString::from(format!("home-since-text-{tag}")))
                        .aria_label(incident.text.clone())
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .text_color(theme.foreground)
                        .child(incident.text.clone())
                        .tooltip(move |window, cx| {
                            cap_width(Tooltip::new(tip.clone())).build(window, cx)
                        })
                        .test_support(),
                )
                .child(
                    div()
                        .flex_none()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(when),
                ),
        )
        .child(
            h_flex()
                .flex_none()
                .items_center()
                .gap_1()
                .child(
                    Button::new(SharedString::from(format!("home-since-open-{tag}")))
                        .xsmall()
                        .outline()
                        .label("Open")
                        .accessibility_label(format!("Open alert: {}", incident.text))
                        .tooltip("Open the cluster and object for this incident.")
                        .on_click(registry::on_click(OpenAlert { tag: tag.clone() })),
                )
                .when_some(incident.recording, |el, rec_id| {
                    el.child(
                        Button::new(SharedString::from(format!("home-since-recording-{tag}")))
                            .xsmall()
                            .outline()
                            .label("Replay")
                            .accessibility_label(format!("Open recording for: {}", incident.text))
                            .tooltip("Open the recording captured for this incident.")
                            .on_click(registry::on_click(OpenRecording {
                                id: rec_id.0,
                                at_ms: Some(incident.at_ms),
                            })),
                    )
                })
                .child(
                    Button::new(SharedString::from(format!("home-since-ack-{tag}")))
                        .xsmall()
                        .ghost()
                        .label("Acknowledge")
                        .accessibility_label(format!("Acknowledge alert: {}", incident.text))
                        .tooltip("Acknowledge this incident in the alert inbox.")
                        .on_click(registry::on_click(AcknowledgeAlert { tag: tag.clone() })),
                ),
        )
        .test_support()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use flint_core::alerts::{
        Alert, AlertEvent, AlertKey, AlertSubject, AlertSummary, FleetSummary,
    };
    use flint_core::handle::{ClusterSummary, ConnectionState};
    use flint_core::kubeconfig::ContextInfo;
    use flint_core::problems::{ProblemKind, ProblemOwner, ProblemSeverity};
    use flint_core::recordings::{RecordingId, RecordingSummary, RecordingTarget};
    use jiff::Timestamp;

    use super::{IncidentKind, build, matching_recording};
    use crate::notifications::Notification;
    use crate::ui::alert_center::{AlertOrigin, Delivery, RecentAlert};

    fn origin(cluster: &str) -> AlertOrigin {
        AlertOrigin::of(&ClusterSummary {
            info: ContextInfo {
                name: cluster.into(),
                cluster: Some(cluster.into()),
                user: None,
                namespace: None,
                server: Some(format!("https://{cluster}.example")),
                proxy_url: None,
                proxy_source: None,
                source: PathBuf::from("kubeconfig"),
            },
            state: ConnectionState::Disconnected,
            generation: 1,
            definition: 1,
            endpoint: 1,
            fingerprint: Some(1),
            write_epoch: 0,
            confirmed: true,
            provisional: false,
            paused: false,
        })
    }

    fn recent(
        tag: &str,
        cluster: &str,
        event: AlertEvent,
        at: &str,
        earlier_run: bool,
        acknowledged: bool,
    ) -> RecentAlert {
        RecentAlert::for_test(
            Notification {
                title: format!("{cluster}: alert"),
                body: format!("body-{tag}"),
                cluster: Arc::from(cluster),
                tag: tag.to_owned(),
            },
            event,
            origin(cluster),
            Delivery::Off,
            at.parse().unwrap(),
            earlier_run,
            acknowledged,
        )
    }

    fn workload_alert(
        cluster: &str,
        ns: &str,
        kind: &str,
        name: &str,
        resolved: bool,
    ) -> AlertEvent {
        let alert = Alert {
            cluster: Arc::from(cluster),
            affected: 1,
            summary: "Container keeps crashing and restarting",
            key: AlertKey {
                kind: ProblemKind::CrashLoop,
                subject: AlertSubject::Workload {
                    namespace: ns.to_owned(),
                    owner: ProblemOwner {
                        group: "apps".to_owned(),
                        kind: kind.to_owned(),
                        name: name.to_owned(),
                    },
                },
            },
        };
        if resolved {
            AlertEvent::Resolved(alert)
        } else {
            AlertEvent::Raised(alert)
        }
    }

    fn recording(
        id: i64,
        context: &str,
        namespace: &str,
        target: RecordingTarget,
        started: &str,
        ended: Option<&str>,
    ) -> RecordingSummary {
        RecordingSummary {
            id: RecordingId(id),
            cluster: 1,
            context: context.to_owned(),
            namespace: namespace.to_owned(),
            target,
            started_ms: started.parse::<Timestamp>().unwrap().as_millisecond(),
            ended_ms: ended.map(|s| s.parse::<Timestamp>().unwrap().as_millisecond()),
            starred: false,
            paused: false,
            bytes: 1024,
            server: Some(format!("https://{context}.example")),
            object: None,
            abandoned: false,
            uncaptured: Default::default(),
        }
    }

    #[test]
    fn hidden_when_empty_or_all_acknowledged_or_before_since() {
        let now: Timestamp = "2026-12-18T16:00:00Z".parse().unwrap();
        let since: Timestamp = "2026-12-18T15:00:00Z".parse().unwrap();
        let zone = jiff::tz::TimeZone::UTC;

        assert!(build([], Some(since), &[], str::to_owned, now, &zone).is_none());

        let old = recent(
            "t1",
            "prod",
            workload_alert("prod", "app", "Deployment", "api", false),
            "2026-12-18T14:00:00Z",
            true,
            false,
        );
        let acked = recent(
            "t2",
            "prod",
            workload_alert("prod", "app", "Deployment", "api", false),
            "2026-12-18T15:30:00Z",
            false,
            true,
        );
        let mut snoozed = recent(
            "t3",
            "prod",
            workload_alert("prod", "app", "Deployment", "api", false),
            "2026-12-18T15:40:00Z",
            false,
            false,
        );
        snoozed.snoozed_until = Some("2026-12-18T17:00:00Z".parse().unwrap());

        assert!(
            build(
                [&old, &acked, &snoozed],
                Some(since),
                &[],
                str::to_owned,
                now,
                &zone
            )
            .is_none()
        );
    }

    #[test]
    fn groups_new_and_resolved_including_earlier_run_and_links_recordings() {
        let now: Timestamp = "2026-12-18T16:00:00Z".parse().unwrap();
        let since: Timestamp = "2026-12-18T14:00:00Z".parse().unwrap();
        let zone = jiff::tz::TimeZone::UTC;

        let resolved_staging = recent(
            "t-res",
            "staging",
            workload_alert("staging", "web", "Deployment", "frontend", true),
            "2026-12-18T15:10:00Z",
            false,
            false,
        );
        let earlier_prod = recent(
            "t-old-run",
            "prod",
            workload_alert("prod", "payments", "Deployment", "checkout", false),
            "2026-12-18T14:30:00Z",
            true,
            false,
        );
        let fleet = recent(
            "t-fleet",
            "prod",
            AlertEvent::FleetSummary(FleetSummary {
                first: Arc::from("prod"),
                clusters: 2,
                new: 3,
                resolved: 0,
                untracked: 0,
                highest: Some(ProblemSeverity::Warning),
            }),
            "2026-12-18T15:20:00Z",
            false,
            false,
        );

        let rec = recording(
            42,
            "prod",
            "payments",
            RecordingTarget::Workload {
                kind: "Deployment".into(),
                name: "checkout".into(),
            },
            "2026-12-18T14:30:10Z",
            Some("2026-12-18T15:00:00Z"),
        );
        let unrelated_rec = recording(
            99,
            "prod",
            "payments",
            RecordingTarget::Workload {
                kind: "Deployment".into(),
                name: "checkout".into(),
            },
            "2026-12-17T10:00:00Z",
            Some("2026-12-17T10:30:00Z"),
        );

        assert_eq!(
            matching_recording(&earlier_prod, &[rec.clone(), unrelated_rec.clone()]),
            Some(RecordingId(42))
        );
        assert_eq!(matching_recording(&earlier_prod, &[unrelated_rec]), None);
        let mut repointed = rec.clone();
        repointed.server = Some("https://elsewhere.example".into());
        assert_eq!(
            matching_recording(&earlier_prod, &[repointed.clone()]),
            None
        );
        // Ended on a connection that can't be told: it may be another server's.
        repointed.server = None;
        assert_eq!(matching_recording(&earlier_prod, &[repointed]), None);

        let summary = build(
            [&fleet, &resolved_staging, &earlier_prod],
            Some(since),
            &[rec],
            str::to_owned,
            now,
            &zone,
        )
        .expect("summary shown");

        assert_eq!(summary.total_new, 4);
        assert_eq!(summary.total_resolved, 1);
        assert_eq!(summary.clusters.len(), 3);
        // Critical ("prod") first, then Warning ("Several clusters"), then Resolved ("staging").
        assert_eq!(summary.clusters[0].cluster, "prod");
        assert_eq!(summary.clusters[0].new_count, 1);
        assert_eq!(summary.clusters[0].resolved_count, 0);
        assert!(summary.clusters[0].incidents[0].earlier_run);
        assert_eq!(
            summary.clusters[0].incidents[0].kind,
            IncidentKind::Critical
        );
        assert_eq!(
            summary.clusters[0].incidents[0].recording,
            Some(RecordingId(42))
        );

        assert_eq!(summary.clusters[1].cluster, "Several clusters");
        assert_eq!(summary.clusters[1].new_count, 3);
        assert_eq!(summary.clusters[1].resolved_count, 0);
        assert_eq!(summary.clusters[1].incidents[0].kind, IncidentKind::Warning);

        assert_eq!(summary.clusters[2].cluster, "staging");
        assert_eq!(summary.clusters[2].new_count, 0);
        assert_eq!(summary.clusters[2].resolved_count, 1);
        assert_eq!(
            summary.clusters[2].incidents[0].kind,
            IncidentKind::Resolved
        );
        assert_eq!(summary.clusters[2].incidents[0].recording, None);
    }

    #[test]
    fn a_recovered_problem_counts_once_and_never_as_critical() {
        let now: Timestamp = "2026-12-18T16:00:00Z".parse().unwrap();
        let zone = jiff::tz::TimeZone::UTC;
        let over: Timestamp = "2026-12-18T15:10:00Z".parse().unwrap();
        let event = |resolved| workload_alert("prod", "app", "Deployment", "api", resolved);
        let alert = |tag, resolved, at| recent(tag, "prod", event(resolved), at, false, false);
        let mut raise = alert("raise", false, "2026-12-18T15:00:00Z");
        raise.recover_for_test(over);
        let recovery = alert("recovery", true, "2026-12-18T15:10:00Z");
        let counts = |alerts: &[&RecentAlert]| {
            let strip = build(alerts.iter().copied(), None, &[], str::to_owned, now, &zone);
            let strip = strip.unwrap();
            let kinds = strip.clusters[0].incidents.iter().map(|i| i.kind);
            assert!(kinds.into_iter().all(|kind| kind == IncidentKind::Resolved));
            (strip.total_new, strip.total_resolved)
        };
        assert_eq!(counts(&[&recovery, &raise]), (0, 1));
        assert_eq!(counts(&[&raise]), (0, 1), "with no entry of its own");
    }

    #[test]
    fn a_recovery_counts_once_and_not_as_another_summarys() {
        let now: Timestamp = "2026-12-18T16:00:00Z".parse().unwrap();
        let zone = jiff::tz::TimeZone::UTC;
        let over: Timestamp = "2026-12-18T15:10:00Z".parse().unwrap();
        let raise = |tag, at| {
            let event = workload_alert("prod", "app", "Deployment", "api", false);
            let mut raise = recent(tag, "prod", event, at, false, false);
            raise.recover_for_test(over);
            raise
        };
        let resolved = |alerts: &[&RecentAlert]| {
            let strip = build(alerts.iter().copied(), None, &[], str::to_owned, now, &zone);
            strip.unwrap().total_resolved
        };
        let first = raise("one", "2026-12-18T15:00:00Z");
        // A later summary of other recoveries says nothing of it.
        let summary = AlertEvent::Summary(AlertSummary {
            cluster: "prod".into(),
            new: 0,
            resolved: 3,
            untracked: 0,
            highest: None,
        });
        let summary = recent("sum", "prod", summary, "2026-12-18T15:40:00Z", false, false);
        let beside_a_summary = resolved(&[&summary, &first]);
        // Two Flints raised the same problem.
        let second = raise("two", "2026-12-18T15:00:01Z");
        assert_eq!((beside_a_summary, resolved(&[&second, &first])), (4, 1));
    }

    #[test]
    fn what_a_summary_tells_and_has_entries_for_counts_once() {
        let now: Timestamp = "2026-12-18T16:00:00Z".parse().unwrap();
        let zone = jiff::tz::TimeZone::UTC;
        let entry = |tag, cluster, name| {
            let event = workload_alert(cluster, "app", "Deployment", name, true);
            let mut entry = recent(tag, cluster, event, "2026-12-18T15:10:00Z", false, false);
            entry.in_summary = true;
            entry
        };
        let (a, b) = (entry("a", "prod", "a"), entry("b", "prod", "b"));
        let other = entry("c", "dev", "c");
        let summary = |resolved| {
            let event = AlertEvent::Summary(AlertSummary {
                cluster: "prod".into(),
                new: 1,
                resolved,
                untracked: 0,
                highest: None,
            });
            recent("sum", "prod", event, "2026-12-18T15:12:00Z", false, false)
        };
        let counts = |alerts: &[&RecentAlert]| {
            let strip = build(alerts.iter().copied(), None, &[], str::to_owned, now, &zone);
            let strip = strip.unwrap();
            (strip.total_new, strip.total_resolved)
        };
        assert_eq!(counts(&[&summary(2), &a, &b, &other]), (1, 3));
        // One it tells has no entry here, as in a history of an earlier version.
        assert_eq!(counts(&[&summary(3), &a, &b]), (1, 3));
        // Its summary was acknowledged, or never came.
        assert_eq!(counts(&[&a, &b]), (0, 2));
    }

    #[test]
    fn a_new_problem_a_summary_counts_is_new_with_or_without_that_summary() {
        let now: Timestamp = "2026-12-18T16:00:00Z".parse().unwrap();
        let zone = jiff::tz::TimeZone::UTC;
        let event = workload_alert("prod", "app", "Deployment", "api", false);
        let mut raise = recent("a", "prod", event, "2026-12-18T15:10:00Z", false, false);
        raise.in_summary = true;
        let event = AlertEvent::Summary(AlertSummary {
            cluster: "prod".into(),
            new: 1,
            resolved: 0,
            untracked: 0,
            highest: None,
        });
        let summary = recent("sum", "prod", event, "2026-12-18T15:12:00Z", false, false);
        let new = |alerts: &[&RecentAlert]| {
            let strip = build(alerts.iter().copied(), None, &[], str::to_owned, now, &zone);
            strip.unwrap().total_new
        };
        assert_eq!(new(&[&raise]), 1);
        assert_eq!(new(&[&summary, &raise]), 1);
    }

    // The owner's screenshot: rows of one earlier run each said "Earlier run ·"; it is said once.
    #[test]
    fn earlier_run_is_said_once_unless_rows_differ_and_clusters_start_folded() {
        let now: Timestamp = "2026-12-18T16:00:00Z".parse().unwrap();
        let zone = jiff::tz::TimeZone::UTC;
        let alert = |tag: &str, cluster: &str, at: &str, earlier: bool| {
            recent(
                tag,
                cluster,
                workload_alert(cluster, "web", "Deployment", tag, false),
                at,
                earlier,
                false,
            )
        };
        let old_a = alert("a", "homelab", "2026-12-18T09:00:00Z", true);
        let old_b = alert("b", "homelab", "2026-12-18T09:05:00Z", true);
        let all_old = build([&old_a, &old_b], None, &[], str::to_owned, now, &zone).unwrap();
        assert!(all_old.all_earlier_run);
        let row = &all_old.clusters[0].incidents[0];
        assert_eq!(row.when, "09:00");
        assert_eq!(all_old.when(row), "09:00");
        assert_eq!(all_old.clusters[0].key, "homelab");
        assert!(
            !all_old.clusters[0].expanded,
            "a cluster starts as one line"
        );

        let new = alert("c", "homelab", "2026-12-18T15:00:00Z", false);
        let mixed = build([&new, &old_a], None, &[], str::to_owned, now, &zone).unwrap();
        assert!(!mixed.all_earlier_run);
        let incidents = &mixed.clusters[0].incidents;
        assert_eq!(mixed.when(&incidents[0]), "15:00");
        assert_eq!(mixed.when(&incidents[1]), "Earlier run · 09:00");

        let expanded = mixed.expand(|key| key == "homelab");
        assert!(expanded.clusters[0].expanded);
        assert!(!expanded.expand(|_| false).clusters[0].expanded);
    }

    #[test]
    fn tags_cover_all_strip_incidents_and_exclude_older_and_snoozed() {
        let now: Timestamp = "2026-12-18T16:00:00Z".parse().unwrap();
        let since: Timestamp = "2026-12-18T15:00:00Z".parse().unwrap();
        let zone = jiff::tz::TimeZone::UTC;

        // Six in-window alerts on one cluster (> MAX_PER_CLUSTER_SHOWN) so we also verify
        // tags() includes incidents beyond the per-cluster display cap.
        let in_window: Vec<RecentAlert> = (0..=super::MAX_PER_CLUSTER_SHOWN)
            .map(|i| {
                recent(
                    &format!("in-{i}"),
                    "prod",
                    workload_alert("prod", "app", "Deployment", &format!("svc-{i}"), false),
                    "2026-12-18T15:30:00Z",
                    false,
                    false,
                )
            })
            .collect();
        let older = recent(
            "older",
            "prod",
            workload_alert("prod", "app", "Deployment", "legacy", false),
            "2026-12-18T14:00:00Z",
            true,
            false,
        );
        let mut snoozed = recent(
            "snoozed",
            "prod",
            workload_alert("prod", "app", "Deployment", "muted", false),
            "2026-12-18T15:40:00Z",
            false,
            false,
        );
        snoozed.snoozed_until = Some("2026-12-18T17:00:00Z".parse().unwrap());

        let all: Vec<&RecentAlert> = in_window.iter().chain([&older, &snoozed]).collect();
        let summary =
            build(all, Some(since), &[], str::to_owned, now, &zone).expect("summary shown");
        let tags = summary.tags();

        assert_eq!(tags.len(), super::MAX_PER_CLUSTER_SHOWN + 1);
        for i in 0..=super::MAX_PER_CLUSTER_SHOWN {
            assert!(tags.contains(&format!("in-{i}")));
        }
        assert!(!tags.contains(&"older".to_owned()));
        assert!(!tags.contains(&"snoozed".to_owned()));
    }

    #[test]
    fn aggregated_summary_counts_new_untracked_and_resolved() {
        let now: Timestamp = "2026-12-18T16:00:00Z".parse().unwrap();
        let zone = jiff::tz::TimeZone::UTC;

        let summary_alert = recent(
            "t-sum",
            "prod",
            AlertEvent::Summary(AlertSummary {
                cluster: Arc::from("prod"),
                new: 12,
                resolved: 5,
                untracked: 0,
                highest: Some(ProblemSeverity::Critical),
            }),
            "2026-12-18T15:30:00Z",
            false,
            false,
        );

        let summary =
            build([&summary_alert], None, &[], str::to_owned, now, &zone).expect("summary shown");
        assert_eq!(summary.total_new, 12);
        assert_eq!(summary.total_resolved, 5);
        assert_eq!(
            summary.heading(),
            "Since you last looked: 12 new, 5 resolved"
        );
        assert_eq!(summary.clusters.len(), 1);
        assert_eq!(summary.clusters[0].new_count, 12);
        assert_eq!(summary.clusters[0].resolved_count, 5);
        assert_eq!(
            summary.clusters[0].incidents[0].kind,
            IncidentKind::Critical
        );

        // Untracked problems in a FleetSummary also count toward new.
        let fleet_alert = recent(
            "t-fleet",
            "prod",
            AlertEvent::FleetSummary(FleetSummary {
                first: Arc::from("prod"),
                clusters: 2,
                new: 2,
                resolved: 3,
                untracked: 4,
                highest: Some(ProblemSeverity::Warning),
            }),
            "2026-12-18T15:35:00Z",
            false,
            false,
        );
        let fleet_summary = build([&fleet_alert], None, &[], str::to_owned, now, &zone)
            .expect("fleet summary shown");
        assert_eq!(fleet_summary.total_new, 6);
        assert_eq!(fleet_summary.total_resolved, 3);
        assert_eq!(fleet_summary.clusters[0].new_count, 6);
        assert_eq!(fleet_summary.clusters[0].resolved_count, 3);
        assert_eq!(
            fleet_summary.clusters[0].incidents[0].kind,
            IncidentKind::Warning
        );
    }

    #[test]
    fn late_recording_overlaps_a_live_problem_but_misses_the_original_alert() {
        let alert = recent(
            "t-now",
            "prod",
            workload_alert("prod", "payments", "Deployment", "checkout", false),
            "2026-12-18T15:00:00Z",
            false,
            false,
        );
        let start = alert.at.as_millisecond();
        let subject = super::alert_subject(&alert.event).unwrap();
        let replay = |rec: &RecordingSummary| {
            super::problem_recording(
                subject,
                "prod",
                Some("https://prod.example"),
                Some(start),
                std::slice::from_ref(rec),
            )
        };
        let mut rec = recording(
            20,
            "prod",
            "payments",
            RecordingTarget::Workload {
                kind: "Deployment".into(),
                name: "checkout".into(),
            },
            "2026-12-18T15:30:00Z",
            None,
        );
        assert_eq!(matching_recording(&alert, std::slice::from_ref(&rec)), None);
        assert_eq!(replay(&rec).unwrap().at_ms, Some(rec.started_ms));
        rec.ended_ms = Some(rec.started_ms + 1000);
        assert_eq!(replay(&rec).unwrap().id, 20);
        rec.started_ms = start - 2000;
        rec.ended_ms = Some(start - 1000);
        assert!(replay(&rec).is_none());
    }

    // Review of #1309: image pulls and StatefulSet shortfalls have no start, so nothing says an
    // ended recording covers them.
    #[test]
    fn a_problem_without_a_start_replays_only_a_running_recording() {
        let alert = workload_alert("prod", "payments", "Deployment", "checkout", false);
        let subject = super::alert_subject(&alert).unwrap();
        let replay = |rec: &RecordingSummary, server| {
            super::problem_recording(subject, "prod", server, None, std::slice::from_ref(rec))
        };
        let here = Some("https://prod.example");
        let mut rec = recording(
            20,
            "prod",
            "payments",
            RecordingTarget::Workload {
                kind: "Deployment".into(),
                name: "checkout".into(),
            },
            "2026-12-18T15:30:00Z",
            None,
        );
        let open = replay(&rec, here).expect("it records the problem now");
        assert_eq!((open.id, open.at_ms), (20, None));
        assert!(replay(&rec, Some("https://elsewhere.example")).is_none());
        assert!(replay(&rec, None).is_none());
        rec.server = None;
        assert!(replay(&rec, here).is_none());
        assert!(replay(&rec, None).is_none(), "two unknowns are no match");
        rec.server = here.map(str::to_owned);
        rec.ended_ms = Some(rec.started_ms + 1000);
        assert!(replay(&rec, here).is_none());
    }

    #[test]
    fn abandoned_open_recording_does_not_match_but_live_open_recording_does() {
        let alert = recent(
            "t-now",
            "prod",
            workload_alert("prod", "payments", "Deployment", "checkout", false),
            "2026-12-18T15:00:00Z",
            false,
            false,
        );
        let target = RecordingTarget::Workload {
            kind: "Deployment".into(),
            name: "checkout".into(),
        };

        let mut abandoned_open = recording(
            10,
            "prod",
            "payments",
            target.clone(),
            "2026-12-10T10:00:00Z",
            None,
        );
        abandoned_open.abandoned = true;

        let live_open = recording(20, "prod", "payments", target, "2026-12-18T14:55:00Z", None);

        assert_eq!(matching_recording(&alert, &[abandoned_open.clone()]), None);
        assert_eq!(
            matching_recording(&alert, &[abandoned_open, live_open]),
            Some(RecordingId(20))
        );
    }
}
