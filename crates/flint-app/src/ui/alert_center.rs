//! Desktop notifications for problems across clusters (#210).
//!
//! [`AlertTracker`] feeds each cluster's telemetry and discovery to the alert engine and turns
//! what it decides into notifications. [`AlertCenter`] runs it in the app, reports what the OS
//! answered, and opens or investigates an alert.
//!
//! - **Reads nothing itself.** It uses what the feeds already hold, so a paused cluster, or one
//!   with no feed, gets no request from here. A feed runs in either watch mode (#715).
//! - **Fails closed.** A kind of problem whose API group discovery could not vouch for is
//!   unchecked: it neither raises nor resolves.
//! - **Pinned.** An alert keeps the identity of the cluster that raised it. Opening it after that
//!   context was removed or re-pointed is refused, whichever cluster is active now.
//! - **Investigate** only copies a plain-text prompt for any agent, through the name checks in
//!   [`event_prompt`]. It writes nothing and starts no agent. It is in the app's menu for every
//!   alert kept, because a banner has no action button without a signed app, and is disabled
//!   there with its reason when no prompt can be made.
//! - **Per cluster.** A cluster's own choice overrides the global setting. A cluster with alerts
//!   off is followed all the same, by a separate engine, so its incidents are recorded and listed
//!   in the inbox. Only the OS notification is left out, and what it had on the way is not sent.
//! - **Kept across restarts.** The inbox is saved on each change ([`incident_history`]),
//!   incidents of clusters with alerts off included. One from an earlier run is listed once its
//!   context shows the server it was raised on, and until then is only kept on disk. It opens
//!   that context only while it still has that server.
//! - **Snooze and test.** Snoozing one inbox entry hides it from the badge for 1, 4 or 24 hours,
//!   and Unsnooze brings it back at once. Both act on the entry's tag, an opaque inbox-entry ID
//!   (not a cluster name; the entry itself belongs to one cluster). Settings can send a test notification and reports its result separately from real alerts.

// module-tests: alert_center_tests.rs

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use flint_core::alerts::{
    AlertConfig, AlertEngine, AlertEvent, AlertKey, AlertSubject, ClusterLimitReached,
    ClusterSnapshot, CoverageLoss,
};
use flint_core::discovery::ClusterDiscovery;
use flint_core::handle::{ActivationRefused, ClusterSummary, ConnectionState, ReadPin};
use flint_core::incident_history::{
    self, Incident, IncidentDelivery, IncidentHistory, IncidentStore, MAX_INCIDENTS,
};
use flint_core::keep_watching::{KeepWatchView, KeepWatching};
use flint_core::problems::ProblemKind;
use flint_core::telemetry::{
    Availability, ClusterTelemetry, FailureCause, FeedDiscovery, KeptCoverage, KindCheck,
    TelemetrySnapshot,
};
use gpui_kit::base::actions::Cancel;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{Sizable as _, WindowExt as _};
use gpui_kit::*;
use jiff::{SignedDuration, Timestamp};
use serde::Deserialize;
#[cfg(any(test, feature = "automation"))]
use serde::Serialize;

use super::clusters::{ClustersModel, Discovered, PickedCluster};
use super::dashboard::HELM_RELEASES_KIND;
use super::quit_flush::QuitFlush;
use super::workspace::SettingsDir;
use super::workspace::forwards::{self, AlertSwitch};
use super::{menu_fit, pending_threshold, registry};
use crate::notifications::investigate_prompt::{InvestigatePrompt, event_prompt};
use crate::notifications::{
    ACCEPTED_TEXT, DeliveryError, Notification, NotificationSender, RECORDING_TAG_PREFIX, clean,
    distinct_labels, platform_sender,
};

/// The most notifications held until the OS answers the permission prompt.
const MAX_HELD: usize = 20;

/// How often a pass runs with no change, since the engine's cooldowns pass with time.
const PASS_EVERY: Duration = Duration::from_secs(15);

/// The snooze lengths the Alerts menu offers, in hours. A request for any other length is
/// rounded to the nearest one that is not shorter, and one past the longest takes the longest.
pub(in crate::ui) const SNOOZE_HOURS: [u32; 3] = [1, 4, 24];

fn snooze_for(hours: u32) -> SignedDuration {
    let hours = SNOOZE_HOURS
        .into_iter()
        .find(|offered| *offered >= hours)
        .unwrap_or(SNOOZE_HOURS[SNOOZE_HOURS.len() - 1]);
    SignedDuration::from_secs(i64::from(hours) * 60 * 60)
}
const TEST_TAG: &str = "flint-test-notification";

/// The shortest time between two passes, so a burst of feed changes is one pass.
const PASS_GAP: Duration = Duration::from_secs(1);

/// How long a cluster may have no feed before its history is dropped. A feed restarting on a
/// reconnect is back well within this, so it keeps its open alerts and does not raise them again.
const UNWATCHED_GRACE: SignedDuration = SignedDuration::from_secs(30);

/// How long the button says the prompt was copied.
const NOTE_TIME: Duration = Duration::from_secs(4);

/// What the setting promises, shown beside it.
pub const COVERAGE: &str =
    "Checks connected clusters with active watches and clusters actively kept watching.";

/// What it does not cover.
pub const NOT_COVERED: &str = "Other clusters have no background detection.";

/// Every kind of problem.
const ALL_KINDS: [ProblemKind; ProblemKind::ALL.len()] = ProblemKind::ALL;

/// Turn desktop notifications on or off.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct ToggleDesktopNotifications;

/// Open the sidebar Alerts view.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct ShowAlerts;

/// Acknowledge one alert in the inbox.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct AcknowledgeAlert {
    pub tag: String,
}

/// Acknowledge specific alerts in the inbox by tag.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct AcknowledgeAlerts {
    pub tags: Vec<String>,
}

/// Snooze one alert in the inbox for 1, 4 or 24 hours (1 when `hours` is left out).
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct SnoozeAlert {
    pub tag: String,
    #[serde(default)]
    pub hours: u32,
}

/// End the snooze of one alert in the inbox.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct UnsnoozeAlert {
    pub tag: String,
}

/// Check desktop notification delivery.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct SendTestNotification;

/// Acknowledge every alert currently in the inbox.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct AcknowledgeAllAlerts {
    // The inbox button pins what was drawn. Direct automation acts on the current inbox.
    #[serde(skip)]
    snapshot: Option<HashMap<String, u32>>,
}

/// Open the exact cluster that raised an alert.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct OpenAlert {
    pub tag: String,
}

/// Open the cluster that raised an alert and copy a read-only prompt for an agent.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct InvestigateAlert {
    pub tag: String,
}

/// What a cluster does about alerts, whatever the global setting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClusterAlertChoice {
    #[default]
    Default,
    On,
    Off,
}

impl ClusterAlertChoice {
    fn stored(self) -> Option<bool> {
        match self {
            Self::Default => None,
            Self::On => Some(true),
            Self::Off => Some(false),
        }
    }

    fn of(stored: Option<bool>) -> Self {
        match stored {
            None => Self::Default,
            Some(true) => Self::On,
            Some(false) => Self::Off,
        }
    }
}

/// Choose whether one cluster posts desktop notifications.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct SetClusterAlerts {
    pub cluster: String,
    pub choice: ClusterAlertChoice,
}

/// The identity of the cluster that raised an alert.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AlertOrigin {
    pub(super) pin: ReadPin,
    generation: u64,
}

impl AlertOrigin {
    pub fn of(summary: &ClusterSummary) -> Self {
        Self {
            pin: summary.read_pin(),
            generation: summary.generation,
        }
    }

    fn holds(&self, summary: &ClusterSummary) -> bool {
        *self == Self::of(summary)
    }
}

/// Why an alert can no longer be acted on, or the cluster that raised it.
pub fn check_origin<'a>(
    context: &str,
    origin: &AlertOrigin,
    clusters: &'a [ClusterSummary],
    label: &str,
) -> Result<&'a ClusterSummary, String> {
    check_origin_for(context, origin, clusters, label, false)
}

/// [`check_origin`], worded for Investigate (`prompt`) or for opening the alert.
fn check_origin_for<'a>(
    context: &str,
    origin: &AlertOrigin,
    clusters: &'a [ClusterSummary],
    label: &str,
    prompt: bool,
) -> Result<&'a ClusterSummary, String> {
    let Some(summary) = clusters.iter().find(|c| c.info.name == context) else {
        return Err(refusal_text(ActivationRefused::Removed, label, prompt));
    };
    if !origin.holds(summary) {
        return Err(refusal_text(ActivationRefused::Changed, label, prompt));
    }
    if summary.paused {
        return Err(refusal_text(ActivationRefused::Paused, label, prompt));
    }
    Ok(summary)
}

/// What to tell the person when an alert's cluster was not opened. `prompt`: it was Investigate
/// (copy prompt) that asked, which opens nothing.
fn refusal_text(refused: ActivationRefused, label: &str, prompt: bool) -> String {
    let label = clean(label);
    // What was not done: the prompt not copied, or the cluster not opened.
    let undone = if prompt {
        "the prompt was not copied"
    } else {
        "it was not opened"
    };
    match refused {
        ActivationRefused::Removed if prompt => {
            format!("\"{label}\" was removed from kubeconfig, so {undone}.")
        }
        ActivationRefused::Removed => {
            format!("\"{label}\" was removed from kubeconfig, so this alert cannot be opened.")
        }
        ActivationRefused::Changed => {
            format!("\"{label}\" changed since this alert was raised, so {undone}.")
        }
        ActivationRefused::Disconnected => format!(
            "\"{label}\" was disconnected, so {undone}. Select it in the sidebar to connect it."
        ),
        ActivationRefused::Paused => {
            format!("\"{label}\" is paused until its kubeconfig is confirmed, so {undone}.")
        }
        ActivationRefused::Stopped => {
            format!("\"{label}\" was not opened because Flint's core stopped.")
        }
    }
}

/// The catalog that may vouch for a cluster's kinds: from its current slot, and only if the last
/// discovery succeeded. After a failure the event still carries the previous result.
fn verified_discovery(found: Option<&Discovered>, generation: u64) -> Option<&ClusterDiscovery> {
    found
        .filter(|d| d.generation == generation && d.error.is_none())
        .and_then(|d| d.discovery.as_deref())
}

/// Sends `notifications` in order, stopping as soon as `live` says they were cancelled and
/// skipping those of a cluster `muted` says has alerts off now.
fn send_batch(
    sender: &dyn NotificationSender,
    notifications: &[Notification],
    live: impl Fn() -> bool,
    muted: impl Fn(&str) -> bool,
) -> Vec<(String, Result<(), DeliveryError>)> {
    let mut answers = Vec::with_capacity(notifications.len());
    for notification in notifications {
        if !live() {
            break;
        }
        if muted(&notification.cluster) {
            continue;
        }
        answers.push((notification.tag.clone(), sender.send(notification)));
    }
    answers
}

/// What is known about a cluster in one pass.
#[derive(Clone, Copy, Debug)]
pub enum Reading<'a> {
    /// Its feed is running.
    Feed {
        snapshot: &'a TelemetrySnapshot,
        discovery: Option<&'a ClusterDiscovery>,
    },
    /// Its feed runs on a kept-watching connection, whose own discovery vouches for its kinds.
    Kept {
        snapshot: &'a TelemetrySnapshot,
        coverage: KeptCoverage,
    },
    /// Its kept connection needs the user to sign in.
    SignIn,
    /// Its connection failed or is starting.
    Lost,
    /// It has no feed: it is neither selected, in the running set nor kept watching, or its
    /// sign-in may not run in the background.
    NotWatched,
}

/// What `summary`'s state and feed say about it.
pub fn reading<'a>(
    summary: &ClusterSummary,
    snapshot: Option<&'a TelemetrySnapshot>,
    discovery: Option<&'a ClusterDiscovery>,
) -> Reading<'a> {
    if summary.paused {
        return Reading::NotWatched;
    }
    if let Some(snapshot) = snapshot {
        return Reading::Feed {
            snapshot,
            discovery,
        };
    }
    match summary.state {
        ConnectionState::Connecting
        | ConnectionState::Failed(_)
        | ConnectionState::AwaitingConfirmation => Reading::Lost,
        ConnectionState::Connected(_) | ConnectionState::Disconnected => Reading::NotWatched,
    }
}

/// [`reading`] of `summary` from `feed`, if that feed was started for the slot `summary` describes.
/// A feed of an earlier slot can still be listed when a new summary arrives, and what it read is
/// about another server.
fn feed_reading<'a>(
    summary: &ClusterSummary,
    feed: Option<&'a ClusterTelemetry>,
    slot: Option<&'a ClusterDiscovery>,
) -> Reading<'a> {
    let feed =
        feed.filter(|feed| feed.generation == summary.generation && !feed.carried && !feed.stopped);
    let snapshot = feed.map(|feed| &*feed.snapshot);
    match (reading(summary, snapshot, slot), feed) {
        (
            Reading::Feed { snapshot, .. },
            Some(ClusterTelemetry {
                discovery: FeedDiscovery::Kept(coverage),
                ..
            }),
        ) => Reading::Kept {
            snapshot,
            coverage: *coverage,
        },
        (reading, _) => reading,
    }
}

/// A sign-in failure still leaves the watch enabled. A queued first attempt or
/// a pause has no outage.
pub fn kept_watching(kept: Option<&KeepWatchView>) -> bool {
    kept.is_some_and(|view| !view.waiting_turn && super::clusters::watch_enabled(view))
}

/// `reading` as Keep Watching status `status` qualifies it. A live feed is always read: a
/// cluster paused only because an unrelated kubeconfig file is unreadable keeps its foreground
/// or running-set feed, and one really paused has none, since [`reading`] sees `summary.paused`.
fn kept_reading(status: Option<KeepWatching>, watching: bool, reading: Reading<'_>) -> Reading<'_> {
    let live = matches!(reading, Reading::Feed { .. } | Reading::Kept { .. });
    match status {
        Some(KeepWatching::Paused) if !live => Reading::NotWatched,
        Some(KeepWatching::SignInNeeded | KeepWatching::NeedsConfirming)
            if watching && matches!(reading, Reading::Lost | Reading::NotWatched) =>
        {
            Reading::SignIn
        }
        _ => reading,
    }
}

fn coverage_loss(snapshot: &TelemetrySnapshot) -> CoverageLoss {
    // Optional APIs absent from this cluster are checked. Prefer actionable
    // authentication failures to a generic watch error from another kind.
    let first = match &snapshot.availability {
        Availability::CannotBeChecked(Some(failure)) => Some(failure.cause),
        _ => None,
    };
    // Current kinds on an unavailable snapshot mean the board kept last values.
    // Any kind failures then belong to that earlier pass too.
    let aged = matches!(snapshot.availability, Availability::CannotBeChecked(_))
        && snapshot
            .kinds
            .iter()
            .any(|(_, check)| *check == KindCheck::Current);
    let failures = snapshot.kinds.iter().filter_map(|(_, check)| match check {
        KindCheck::Failed(failure) if !aged => Some(failure.cause),
        _ => None,
    });
    let mut denied = false;
    for cause in first.into_iter().chain(failures) {
        match cause {
            FailureCause::LoginFailed => return CoverageLoss::SignIn,
            FailureCause::Forbidden => denied = true,
            FailureCause::Failed | FailureCause::NotServed => {}
        }
    }
    if denied {
        CoverageLoss::Forbidden
    } else if matches!(
        snapshot.availability,
        Availability::CannotBeChecked(_) | Availability::Starting
    ) {
        CoverageLoss::Unreachable
    } else {
        CoverageLoss::Incomplete
    }
}

/// The kinds of problem discovery cannot vouch for: all of them until it has run.
pub fn out_of_scope_kinds(discovery: Option<&ClusterDiscovery>) -> Vec<ProblemKind> {
    let Some(discovery) = discovery else {
        return ALL_KINDS.to_vec();
    };
    let incomplete = |group: &str| {
        discovery.incomplete_groups.iter().any(|name| {
            name.eq_ignore_ascii_case(group)
                || (group.is_empty() && name.eq_ignore_ascii_case("core"))
        })
    };
    ALL_KINDS
        .into_iter()
        .filter(|kind| kind.api_groups().iter().any(|group| incomplete(group)))
        .collect()
}

/// Clusters with alerts off now, and how often each was turned off, shared with batches being
/// sent. A batch stays cancelled for a cluster turned off since it started, even if back on.
#[derive(Debug, Default)]
struct MutedClusters {
    now: HashSet<String>,
    turned_off: HashMap<String, u64>,
}

impl MutedClusters {
    /// Makes `muted` the clusters with alerts off. Returns those just turned off, and whether
    /// any came back on.
    fn set(&mut self, muted: HashSet<String>) -> (Vec<String>, bool) {
        let newly: Vec<String> = muted.difference(&self.now).cloned().collect();
        let back_on = self.now.difference(&muted).next().is_some();
        for cluster in &newly {
            *self.turned_off.entry(cluster.clone()).or_default() += 1;
        }
        self.now = muted;
        (newly, back_on)
    }

    /// Whether a batch that started at `since` must not send for `cluster`.
    fn blocks(&self, cluster: &str, since: &HashMap<String, u64>) -> bool {
        self.now.contains(cluster) || self.turned_off.get(cluster) != since.get(cluster)
    }
}

/// One cluster's input to a pass.
#[derive(Clone, Debug)]
pub struct TrackerInput<'a> {
    pub cluster: Arc<str>,
    pub origin: AlertOrigin,
    /// What the notification calls it ([`flint_core::display::ClusterNames::with_real`]).
    pub label: String,
    pub reading: Reading<'a>,
    /// It is kept watching ([`kept_watching`]), so it should be readable whether or not it has
    /// been read yet: while no feed of it can read it, its outage runs, from the launch on.
    pub watching: bool,
    /// Notifications are on for it. Off, its incidents are still followed and listed, and only
    /// the OS notification is left out.
    pub deliver: bool,
}

/// What the OS last said about a notification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Delivery {
    /// Not answered yet.
    Sending,
    /// Held until the OS answers the permission prompt.
    AwaitingPermission,
    /// The OS accepted it, which does not prove it was shown.
    Accepted,
    /// Alerts were turned off before an answer arrived.
    Cancelled,
    Refused(DeliveryError),
    /// Recorded only: notifications are off for its cluster.
    Off,
    /// Never sent: too many waited for the permission to notify.
    Dropped,
}

impl Delivery {
    fn text(&self) -> String {
        match self {
            Self::Sending => "Sending the last notification…".to_owned(),
            Self::AwaitingPermission => "Waiting for permission to notify…".to_owned(),
            Self::Accepted => ACCEPTED_TEXT.to_owned(),
            Self::Cancelled => "Not sent: alerts were turned off.".to_owned(),
            Self::Refused(error) => error.message(),
            Self::Off => "Not sent: alerts are off for this cluster.".to_owned(),
            Self::Dropped => {
                "Not sent: too many alerts were waiting for permission to notify.".to_owned()
            }
        }
    }

    /// What is saved of it. An answer still waited for will not outlive the process.
    fn stored(&self) -> IncidentDelivery {
        match self {
            Self::Off => IncidentDelivery::Off,
            Self::Dropped => IncidentDelivery::Dropped,
            Self::Accepted => IncidentDelivery::Accepted,
            Self::Cancelled => IncidentDelivery::Cancelled,
            Self::Refused(DeliveryError::NotPermitted) => IncidentDelivery::NotPermitted,
            Self::Refused(DeliveryError::NeedsAppBundle) => IncidentDelivery::NeedsAppBundle,
            Self::Refused(DeliveryError::Failed(_)) => IncidentDelivery::Failed,
            Self::Sending | Self::AwaitingPermission | Self::Refused(DeliveryError::Unanswered) => {
                IncidentDelivery::Unanswered
            }
        }
    }

    fn restored(stored: IncidentDelivery) -> Self {
        match stored {
            IncidentDelivery::Off => Self::Off,
            IncidentDelivery::Dropped => Self::Dropped,
            IncidentDelivery::Accepted => Self::Accepted,
            IncidentDelivery::Cancelled => Self::Cancelled,
            IncidentDelivery::NotPermitted => Self::Refused(DeliveryError::NotPermitted),
            IncidentDelivery::NeedsAppBundle => Self::Refused(DeliveryError::NeedsAppBundle),
            IncidentDelivery::Unanswered => Self::Refused(DeliveryError::Unanswered),
            IncidentDelivery::Failed => Self::Refused(DeliveryError::Failed(
                "the system reported an error".to_owned(),
            )),
        }
    }

    #[cfg(any(test, feature = "automation"))]
    fn state(&self) -> &'static str {
        match self {
            Self::Sending => "sending",
            Self::AwaitingPermission => "awaiting_permission",
            Self::Accepted => "accepted",
            Self::Cancelled => "cancelled",
            Self::Off => "off",
            Self::Dropped => "dropped",
            Self::Refused(DeliveryError::NotPermitted) => "not_permitted",
            Self::Refused(DeliveryError::NeedsAppBundle) => "needs_app_bundle",
            Self::Refused(DeliveryError::Unanswered) => "unknown",
            Self::Refused(DeliveryError::Failed(_)) => "failed",
        }
    }
}

enum TestOutcome {
    Sending,
    Answered(Result<(), DeliveryError>),
}

/// An alert the app can still open.
#[derive(Clone, Debug)]
pub struct RecentAlert {
    pub notification: Notification,
    pub event: AlertEvent,
    pub origin: AlertOrigin,
    pub delivery: Delivery,
    /// Acknowledgement only flags this stored entry. Engine keys and cooldowns, cluster muting
    /// and notification delivery are independent, so each new event notifies with a fresh,
    /// unacknowledged tag.
    pub acknowledged: bool,
    pub snoozed_until: Option<Timestamp>,
    /// When it was raised.
    pub at: Timestamp,
    history: IncidentHistory,
    recording: Option<flint_core::recordings::RecordingId>,
    /// Names the incident in every run, and in the history other processes share.
    id: String,
    /// How many times its saved state changed.
    revision: u32,
    /// Read back from the history: [`Self::origin`] is the context as it was when it was listed,
    /// and only its server is the raising run's.
    pub earlier_run: bool,
}

impl RecentAlert {
    pub(super) fn server(&self) -> Option<&str> {
        self.origin.pin.server.as_deref()
    }

    /// The identity to act on it with now. Slots and definitions are numbered per run, so an
    /// alert of an earlier run follows its context for as long as that has the same server,
    /// compared exactly.
    fn origin_now(&self, clusters: &[ClusterSummary]) -> AlertOrigin {
        let same_server = |c: &&ClusterSummary| {
            *c.info.name == *self.notification.cluster && c.info.server == self.origin.pin.server
        };
        self.earlier_run
            .then(|| clusters.iter().find(same_server))
            .flatten()
            .map_or_else(|| self.origin.clone(), AlertOrigin::of)
    }

    /// Notes a change to what is saved of it.
    fn changed(&mut self) {
        self.revision = self.revision.saturating_add(1);
    }

    /// Whether it belongs to `cluster` on `server`.
    fn belongs(&self, cluster: &str, server: Option<&str>) -> bool {
        &*self.notification.cluster == cluster && self.origin.pin.server.as_deref() == server
    }

    /// What the history saves of it. One raised with no server could never be matched again.
    fn incident(&self) -> Option<Incident> {
        Some(Incident {
            id: self.id.clone(),
            revision: self.revision,
            cluster: Arc::clone(&self.notification.cluster),
            server: self.origin.pin.server.clone()?,
            at: self.at,
            history: self.history,
            recording: self.recording,
            title: self.notification.title.clone(),
            body: self.notification.body.clone(),
            delivery: self.delivery.stored(),
            acknowledged: self.acknowledged,
            snoozed_until: self.snoozed_until,
            event: self.event.clone(),
        })
    }

    #[cfg(test)]
    pub(in crate::ui) fn for_test(
        notification: Notification,
        event: AlertEvent,
        origin: AlertOrigin,
        delivery: Delivery,
        at: Timestamp,
        earlier_run: bool,
        acknowledged: bool,
    ) -> Self {
        let id = format!("id-{}", notification.tag);
        Self {
            notification,
            event,
            origin,
            delivery,
            acknowledged,
            snoozed_until: None,
            at,
            history: IncidentHistory::new(at),
            recording: None,
            id,
            revision: 0,
            earlier_run,
        }
    }
}

/// Decides what to notify about from each pass; see the [module docs](self).
#[derive(Debug)]
pub struct AlertTracker {
    engine: AlertEngine,
    /// Follows the clusters whose notifications are off, so their incidents are recorded and
    /// never summarised into, or sent with, those of clusters that notify.
    quiet_engine: AlertEngine,
    /// The clusters [`Self::quiet_engine`] follows.
    quiet: HashSet<Arc<str>>,
    origins: HashMap<Arc<str>, AlertOrigin>,
    unwatched_since: HashMap<Arc<str>, Timestamp>,
    /// Clusters whose last pass could check every kind of problem.
    checked: BTreeSet<Arc<str>>,
    recent: VecDeque<RecentAlert>,
    /// Incidents of earlier runs whose context has not shown their server yet, oldest first.
    waiting: Vec<Incident>,
    /// The server each context of an earlier run's incident had when kubeconfig last listed it
    /// in this run. Another process or kubeconfig can hold a context of the same name on another
    /// server, so a context that goes takes only the incidents of the server it had here.
    listed: HashMap<Arc<str>, Option<String>>,
    /// Unique to this process, so a notification left from an earlier run matches nothing.
    run: String,
    next: u64,
    /// The events of the notifications to deliver since the last [`Self::take_outbox`], for the
    /// alert webhooks: kept apart from the inbox, whose bounds can drop an entry in the pass that
    /// made it.
    outbox: Vec<AlertEvent>,
}

impl AlertTracker {
    pub fn new(run: String) -> Self {
        Self {
            engine: AlertEngine::new(AlertConfig::default()),
            quiet_engine: AlertEngine::new(AlertConfig::default()),
            quiet: HashSet::new(),
            origins: HashMap::new(),
            unwatched_since: HashMap::new(),
            checked: BTreeSet::new(),
            recent: VecDeque::new(),
            waiting: Vec::new(),
            listed: HashMap::new(),
            run,
            next: 0,
            outbox: Vec::new(),
        }
    }

    /// Takes the events of the notifications to deliver since the last call.
    pub fn take_outbox(&mut self) -> Vec<AlertEvent> {
        std::mem::take(&mut self.outbox)
    }

    /// A tracker whose engine runs on `config`, so a test need not wait the default outage.
    #[cfg(test)]
    pub(super) fn with_config(run: String, config: AlertConfig) -> Self {
        Self {
            engine: AlertEngine::new(config),
            quiet_engine: AlertEngine::new(config),
            ..Self::new(run)
        }
    }

    fn forget(&mut self, cluster: &str) {
        self.engine.forget(cluster);
        self.quiet_engine.forget(cluster);
        self.origins.remove(cluster);
        self.unwatched_since.remove(cluster);
        self.checked.remove(cluster);
    }

    /// Drops the alerts of contexts that left kubeconfig, whether or not they were still tracked,
    /// listed or waiting. `present` gives the server of each context kubeconfig lists now.
    ///
    /// An incident of an earlier run goes only if the context that left had its server, compared
    /// exactly, when this run last listed it: a context of the same name may belong to another
    /// process or kubeconfig and point elsewhere. One whose server is not known to match stays,
    /// and one listed whose context no longer shows its server waits again, kept but not shown,
    /// until [`Self::resume`] finds that server again. Returns whether the inbox or the history
    /// changed.
    fn purge_removed<'a>(&mut self, present: impl Fn(&str) -> Option<Option<&'a str>>) -> bool {
        let before = (self.recent.len(), self.waiting.len());
        let listed = &self.listed;
        let removed_on = |cluster: &str, server: Option<&str>| {
            present(cluster).is_none()
                && listed
                    .get(cluster)
                    .is_some_and(|last| last.as_deref() == server)
        };
        let mut unlisted = Vec::new();
        self.recent.retain(|r| {
            let cluster = &r.notification.cluster;
            if !r.earlier_run {
                // Raised in this run, on this run's context.
                return present(cluster).is_some();
            }
            let server = r.origin.pin.server.as_deref();
            if removed_on(cluster, server) {
                return false;
            }
            if present(cluster) == Some(server) {
                return true;
            }
            // Its context left or shows another server: never listed against another cluster.
            unlisted.extend(r.incident());
            false
        });
        self.waiting
            .retain(|i| !removed_on(&i.cluster, Some(i.server.as_str())));
        if !unlisted.is_empty() {
            self.waiting.extend(unlisted);
            self.waiting.sort_by_key(|i| i.at);
        }
        let mut listed = HashMap::new();
        let clusters = (self.recent.iter().filter(|r| r.earlier_run))
            .map(|r| &r.notification.cluster)
            .chain(self.waiting.iter().map(|i| &i.cluster));
        for cluster in clusters {
            if let Some(server) = present(cluster) {
                listed.insert(Arc::clone(cluster), server.map(str::to_owned));
            }
        }
        self.listed = listed;
        (self.recent.len(), self.waiting.len()) != before
    }

    /// Cancels what was still on its way to the OS for `cluster`. Its alerts stay listed and its
    /// incident state is kept.
    fn cancel_pending(&mut self, cluster: &str) {
        for recent in &mut self.recent {
            if &*recent.notification.cluster == cluster
                && matches!(
                    recent.delivery,
                    Delivery::Sending | Delivery::AwaitingPermission
                )
            {
                recent.delivery = Delivery::Cancelled;
                recent.changed();
            }
        }
    }

    /// Moves `cluster`'s incident state to the engine of its new kind, so what was open stays
    /// open there: nothing raised again, and a recovery still reported. Turning notifications off
    /// also cancels what was on its way.
    fn switch_engine(&mut self, cluster: &Arc<str>, deliver: bool) {
        let (from, to) = if deliver {
            (&mut self.quiet_engine, &mut self.engine)
        } else {
            (&mut self.engine, &mut self.quiet_engine)
        };
        if let Some(history) = from.take_history(cluster) {
            to.adopt_history(cluster, history);
        }
        if deliver {
            self.quiet.remove(cluster);
        } else {
            self.quiet.insert(Arc::clone(cluster));
            self.cancel_pending(cluster);
        }
    }

    /// Applies one pass and returns what to send.
    pub fn observe(&mut self, inputs: &[TrackerInput<'_>], now: Timestamp) -> Vec<Notification> {
        let gone: Vec<Arc<str>> = self
            .origins
            .keys()
            .filter(|known| !inputs.iter().any(|input| input.cluster == **known))
            .cloned()
            .collect();
        for cluster in gone {
            self.forget(&cluster);
        }
        self.quiet
            .retain(|known| inputs.iter().any(|input| input.cluster == *known));
        self.purge_removed(|cluster| {
            let input = inputs.iter().find(|i| &*i.cluster == cluster)?;
            Some(input.origin.pin.server.as_deref())
        });
        self.resume(now, |cluster| {
            let input = inputs.iter().find(|i| &*i.cluster == cluster)?;
            Some(input.origin.clone())
        });
        let mut sent = Vec::new();
        for input in inputs {
            // A context that now means another cluster shares no history with the old one.
            if self
                .origins
                .get(&input.cluster)
                .is_some_and(|origin| *origin != input.origin)
            {
                self.forget(&input.cluster);
            }
            // Turning notifications on or off for a cluster carries its state to the engine of
            // its new kind. Its alerts stay listed.
            if self.quiet.contains(&input.cluster) == input.deliver {
                self.switch_engine(&input.cluster, input.deliver);
            }
            let events = match input.reading {
                Reading::NotWatched if !input.watching => {
                    self.note_unwatched(&input.cluster, now);
                    continue;
                }
                Reading::Lost | Reading::NotWatched | Reading::SignIn => {
                    self.unwatched_since.remove(&input.cluster);
                    self.checked.remove(&input.cluster);
                    self.unavailable(input, now)
                }
                Reading::Feed { snapshot, .. } | Reading::Kept { snapshot, .. } => {
                    self.unwatched_since.remove(&input.cluster);
                    let out_of_scope = match input.reading {
                        Reading::Kept { coverage, .. } => coverage.unchecked(),
                        Reading::Feed { discovery, .. } => out_of_scope_kinds(discovery),
                        _ => ALL_KINDS.to_vec(),
                    };
                    let mut unchecked = snapshot.unchecked.clone();
                    // A kind out of scope is not vouched for at all, even in part.
                    let partial: Vec<ProblemKind> = snapshot
                        .partial
                        .iter()
                        .filter(|kind| !out_of_scope.contains(kind))
                        .copied()
                        .collect();
                    for kind in out_of_scope {
                        if !unchecked.contains(&kind) {
                            unchecked.push(kind);
                        }
                    }
                    let full = snapshot.availability == Availability::Checked
                        && unchecked.is_empty()
                        && snapshot.unverified.is_empty();
                    if full {
                        self.checked.insert(Arc::clone(&input.cluster));
                    } else {
                        self.checked.remove(&input.cluster);
                    }
                    self.engine_of(&input.cluster)
                        .suppress(&input.cluster, &snapshot.suppressed);
                    if let Some(server) = input.origin.pin.server.as_deref() {
                        for key in &snapshot.suppressed {
                            if let Some((tag, _)) = self.problem_alert(&input.cluster, server, key)
                            {
                                self.acknowledge(&tag);
                                if self.find(&tag).is_some_and(|entry| {
                                    matches!(entry.delivery, Delivery::AwaitingPermission)
                                }) {
                                    self.delivered(&tag, Delivery::Cancelled);
                                }
                            }
                        }
                    }
                    match snapshot.alert_snapshot() {
                        ClusterSnapshot::Available {
                            problems,
                            unverified,
                            ..
                        } => {
                            let pass = ClusterSnapshot::Available {
                                problems,
                                unchecked: &unchecked,
                                unverified,
                                partial: &partial,
                            };
                            let engine = self.engine_of(&input.cluster);
                            if !input.watching {
                                engine.observe(&input.cluster, now, pass)
                            } else if full {
                                engine.observe_full_check(&input.cluster, now, pass)
                            } else {
                                engine.observe_coverage_loss(
                                    &input.cluster,
                                    now,
                                    pass,
                                    coverage_loss(snapshot),
                                )
                            }
                        }
                        ClusterSnapshot::Unavailable => self.unavailable(input, now),
                    }
                }
            };
            let events = match events {
                Ok(events) => events,
                Err(limit) => {
                    self.checked.remove(&input.cluster);
                    tracing::warn!("desktop notifications: {limit}");
                    continue;
                }
            };
            // A cluster the engine did not admit holds no entry here either.
            if self.engine_of(&input.cluster).tracks(&input.cluster) {
                self.origins
                    .insert(Arc::clone(&input.cluster), input.origin.clone());
            } else {
                // Its expected outage ended unreported, or it was never admitted.
                self.origins.remove(&input.cluster);
            }
            for event in events {
                let notification = self.record(event, input, now);
                if input.deliver {
                    sent.push(notification);
                }
            }
        }
        for quiet in [false, true] {
            let engine = if quiet {
                &mut self.quiet_engine
            } else {
                &mut self.engine
            };
            let Some(event) = engine.take_fleet_summary(now) else {
                continue;
            };
            let first = match &event {
                AlertEvent::FleetSummary(summary) => Some(&summary.first),
                AlertEvent::Summary(summary) => Some(&summary.cluster),
                _ => None,
            };
            let input = first.and_then(|first| inputs.iter().find(|i| i.cluster == *first));
            if let Some(input) = input {
                let notification = self.record(event, input, now);
                if input.deliver {
                    sent.push(notification);
                }
            }
        }
        sent
    }

    /// The engine that follows `cluster`: the quiet one while its notifications are off.
    fn engine_of(&mut self, cluster: &str) -> &mut AlertEngine {
        if self.quiet.contains(cluster) {
            &mut self.quiet_engine
        } else {
            &mut self.engine
        }
    }

    /// A pass that could not read `input`'s cluster. One kept watching starts its outage even if
    /// it has never been read.
    fn unavailable(
        &mut self,
        input: &TrackerInput<'_>,
        now: Timestamp,
    ) -> Result<Vec<AlertEvent>, ClusterLimitReached> {
        if input.watching {
            let reason = match input.reading {
                Reading::SignIn => CoverageLoss::SignIn,
                Reading::Feed { snapshot, .. } | Reading::Kept { snapshot, .. } => {
                    coverage_loss(snapshot)
                }
                _ => CoverageLoss::Unreachable,
            };
            self.engine_of(&input.cluster).observe_coverage_loss(
                &input.cluster,
                now,
                ClusterSnapshot::Unavailable,
                reason,
            )
        } else {
            self.engine_of(&input.cluster).observe(
                &input.cluster,
                now,
                ClusterSnapshot::Unavailable,
            )
        }
    }

    /// A cluster with no feed is unreadable at once, so its groups are unknown and no cooldown
    /// runs. Its history is dropped once that has lasted [`UNWATCHED_GRACE`].
    fn note_unwatched(&mut self, cluster: &Arc<str>, now: Timestamp) {
        self.checked.remove(cluster);
        if !self.origins.contains_key(cluster) {
            return;
        }
        // An outage only expected has no history to keep: a later one starts its own timer.
        if self.engine_of(cluster).expected_only(cluster) {
            self.forget(cluster);
            return;
        }
        self.engine_of(cluster).mark_unknown(cluster);
        let since = *self
            .unwatched_since
            .entry(Arc::clone(cluster))
            .or_insert(now);
        if now.duration_since(since) >= UNWATCHED_GRACE {
            self.forget(cluster);
        }
    }

    fn record(
        &mut self,
        event: AlertEvent,
        input: &TrackerInput<'_>,
        now: Timestamp,
    ) -> Notification {
        let tag = self.next_tag();
        let notification = Notification::from_event(&event, &input.label).tagged(tag);
        if input.deliver {
            self.outbox.push(event.clone());
        }

        self.recent.push_back(RecentAlert {
            id: format!("{}-{}", self.run, self.next),
            revision: 0,
            notification: notification.clone(),
            event,
            origin: input.origin.clone(),
            delivery: if input.deliver {
                Delivery::Sending
            } else {
                Delivery::Off
            },
            acknowledged: false,
            snoozed_until: None,
            at: now,
            history: IncidentHistory::new(now),
            recording: None,
            earlier_run: false,
        });
        self.trim();
        notification
    }

    fn next_tag(&mut self) -> String {
        self.next += 1;
        format!("flint-alert-{}-{}", self.run, self.next)
    }

    /// Keep actionable entries longest when the inbox hits its safety ceiling.
    fn trim(&mut self) {
        while self.recent.len() > MAX_INCIDENTS {
            // Replay needs each resolution until the raises it closes have aged out,
            // even when the resolution itself was acknowledged.
            let oldest = self
                .recent
                .iter()
                .position(|r| r.acknowledged && !matches!(r.event, AlertEvent::Resolved(_)))
                .or_else(|| {
                    self.recent.iter().position(|r| {
                        !matches!(r.event, AlertEvent::Raised(_) | AlertEvent::Resolved(_))
                    })
                })
                .unwrap_or(0);
            self.recent.remove(oldest);
        }
    }

    /// Takes the history of earlier runs, oldest first, to list as [`Self::resume`] finds their
    /// contexts.
    pub fn restore(&mut self, incidents: Vec<Incident>) {
        self.waiting = incidents;
    }

    /// Lists the waiting incidents whose context `present` shows with the server they were raised
    /// on, as far as the bounds keep them. Each gets a tag of this run, so a notification left
    /// from an earlier one still matches nothing. Returns whether any waited no longer.
    pub fn resume(
        &mut self,
        now: Timestamp,
        present: impl Fn(&str) -> Option<AlertOrigin>,
    ) -> bool {
        let keep = |at| now.duration_since(at) <= incident_history::DEFAULT_MAX_AGE;
        let before = (self.recent.len(), self.waiting.len());
        self.recent.retain(|r| keep(r.at));
        self.waiting.retain(|i| keep(i.at));
        let mut resumed = before != (self.recent.len(), self.waiting.len());
        for incident in std::mem::take(&mut self.waiting) {
            let context = present(&incident.cluster);
            if let Some(context) = &context {
                self.listed
                    .insert(Arc::clone(&incident.cluster), context.pin.server.clone());
            }
            let origin = context
                .filter(|origin| origin.pin.server.as_deref() == Some(incident.server.as_str()));
            let Some(origin) = origin else {
                self.waiting.push(incident);
                continue;
            };
            let tag = self.next_tag();
            let at = self.recent.partition_point(|r| r.at <= incident.at);
            let mut alert = RecentAlert {
                notification: Notification {
                    title: incident.title,
                    body: incident.body,
                    cluster: incident.cluster,
                    tag,
                },
                event: incident.event,
                origin,
                delivery: Delivery::restored(incident.delivery),
                acknowledged: incident.acknowledged,
                snoozed_until: incident.snoozed_until,
                at: incident.at,
                history: incident.history,
                recording: incident.recording,
                id: incident.id,
                revision: incident.revision,
                earlier_run: true,
            };
            // A snooze that ran out while Flint was closed.
            if alert.snoozed_until.is_some_and(|until| until <= now) {
                alert.snoozed_until = None;
                alert.changed();
            }
            self.recent.insert(at, alert);
            resumed = true;
        }
        if resumed {
            self.trim();
        }
        resumed
    }

    fn link_recordings(&mut self, recordings: &[flint_core::recordings::RecordingSummary]) -> bool {
        let mut changed = false;
        for alert in &mut self.recent {
            if alert.recording.is_none()
                && let Some(id) = super::since_last_looked::matching_recording(alert, recordings)
            {
                alert.recording = Some(id);
                alert.changed();
                changed = true;
            }
        }
        changed
    }

    /// The history as it should be saved: the inbox and what still waits to be listed.
    pub fn incidents(&self) -> Vec<Incident> {
        let listed = self.recent.iter().filter_map(RecentAlert::incident);
        incident_history::bounded(listed.chain(self.waiting.iter().cloned()).collect())
    }

    /// Changes whenever an entry is added, removed or acknowledged.
    fn inbox_version(&self) -> (u64, usize, usize, usize) {
        (
            self.next,
            self.recent.len(),
            self.waiting.len(),
            self.unacknowledged_count(),
        )
    }

    pub fn find(&self, tag: &str) -> Option<&RecentAlert> {
        self.recent.iter().find(|r| r.notification.tag == tag)
    }

    /// Returns whether the entry became acknowledged.
    pub fn acknowledge(&mut self, tag: &str) -> bool {
        let Some(alert) = self.recent.iter_mut().find(|r| r.notification.tag == tag) else {
            return false;
        };
        let changed = !alert.acknowledged;
        if changed {
            alert.changed();
        }
        alert.acknowledged = true;
        alert.snoozed_until = None;
        changed
    }

    fn bulk_action(&self) -> AcknowledgeAllAlerts {
        AcknowledgeAllAlerts {
            snapshot: Some(
                self.recent
                    .iter()
                    .filter(|r| !r.acknowledged)
                    .map(|r| (r.id.clone(), r.revision))
                    .collect(),
            ),
        }
    }

    fn acknowledge_all(&mut self, action: &AcknowledgeAllAlerts) {
        for alert in &mut self.recent {
            if alert.acknowledged
                || action
                    .snapshot
                    .as_ref()
                    .is_some_and(|snapshot| snapshot.get(&alert.id) != Some(&alert.revision))
            {
                continue;
            }
            alert.changed();
            alert.acknowledged = true;
            alert.snoozed_until = None;
        }
    }

    /// Snoozes a stored entry once, until its snooze expires or it is acknowledged.
    pub fn snooze(&mut self, tag: &str, now: Timestamp, hours: u32) -> bool {
        let Some(alert) = self.recent.iter_mut().find(|r| r.notification.tag == tag) else {
            return false;
        };
        if alert.acknowledged || alert.snoozed_until.is_some() {
            return false;
        }
        alert.snoozed_until = Some(now + snooze_for(hours));
        alert.changed();
        true
    }

    /// Ends a snooze at once. Returns whether the entry was snoozed.
    pub fn unsnooze(&mut self, tag: &str) -> bool {
        let Some(alert) = self.recent.iter_mut().find(|r| r.notification.tag == tag) else {
            return false;
        };
        if alert.snoozed_until.is_none() {
            return false;
        }
        alert.snoozed_until = None;
        alert.changed();
        true
    }

    pub fn expire_snoozes(&mut self, now: Timestamp) -> bool {
        let mut changed = false;
        for alert in &mut self.recent {
            if alert.snoozed_until.is_some_and(|until| until <= now) {
                alert.snoozed_until = None;
                alert.changed();
                changed = true;
            }
        }
        changed
    }

    /// Unacknowledged problem alerts in the inbox. Recovery events do not need attention.
    pub fn unacknowledged_count(&self) -> usize {
        self.recent
            .iter()
            .filter(|r| {
                !r.acknowledged
                    && r.snoozed_until.is_none()
                    && inbox::Level::of(&r.event).needs_attention()
            })
            .count()
    }

    /// Records what the OS answered.
    pub fn delivered(&mut self, tag: &str, delivery: Delivery) {
        if let Some(recent) = self.recent.iter_mut().find(|r| r.notification.tag == tag)
            && recent.delivery != delivery
        {
            recent.delivery = delivery;
            recent.changed();
        }
    }

    /// Newest first.
    pub fn recent(&self) -> impl Iterator<Item = &RecentAlert> {
        self.recent.iter().rev()
    }

    /// The newest inbox entry raised for `key` on `cluster` at `server`, if it is not
    /// acknowledged: what a problem row's Snooze acts on. Its tag, and whether it is snoozed now.
    /// An acknowledged newest raise offers none: an older raise is another incident.
    pub fn problem_alert(
        &self,
        cluster: &str,
        server: &str,
        key: &AlertKey,
    ) -> Option<(String, bool)> {
        self.recent()
            .find(|recent| {
                recent.belongs(cluster, Some(server))
                    && matches!(&recent.event, AlertEvent::Raised(alert) if alert.key == *key)
            })
            .filter(|recent| !recent.acknowledged)
            .map(|recent| {
                (
                    recent.notification.tag.clone(),
                    recent.snoozed_until.is_some(),
                )
            })
    }
}

/// What the automation channel reports.
#[cfg(any(test, feature = "automation"))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AlertsState {
    pub enabled: bool,
    /// Clusters whose own choice or the global setting has alerts off.
    pub muted: Vec<String>,
    /// What the OS last answered: `none`, `sending`, `awaiting_permission`, `accepted`,
    /// `cancelled`, `dropped`, `not_permitted`, `needs_app_bundle`, `unknown` or `failed`.
    pub delivery: &'static str,
    /// Clusters whose last pass could check every kind of problem.
    pub checked: Vec<String>,
    pub recent: Vec<AlertRowState>,
    pub unacknowledged: usize,
}

/// One alert in [`AlertsState`].
#[cfg(any(test, feature = "automation"))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AlertRowState {
    pub tag: String,
    pub cluster: String,
    pub title: String,
    pub body: String,
    pub delivery: &'static str,
    pub acknowledged: bool,
    pub snoozed: bool,
    /// When it was raised.
    pub at: String,
    /// Read back from the history of an earlier run.
    pub earlier_run: bool,
}

/// The running notifications of the app.
pub struct AlertCenter {
    model: Entity<ClustersModel>,
    sender: Arc<dyn NotificationSender>,
    tracker: AlertTracker,
    /// Whether any cluster may alert.
    enabled: bool,
    /// The global setting, which a cluster's own choice overrides.
    global: bool,
    exceptions: usize,
    /// Clusters with alerts off, shared with a batch being sent.
    muted: Arc<Mutex<MutedClusters>>,
    /// An overview to show once the workspace is on this cluster.
    overview: Option<AlertOverview>,
    /// The object an opened alert is about, until it shows or proves gone.
    following: Option<Following>,
    /// Activations asked for by a click and not answered yet: the cluster and the navigation
    /// epoch of the click.
    activating: Vec<(String, u64)>,
    /// What the OS last answered about a real alert, or about the permission it was asked for.
    /// Turning alerts off or on again keeps it: only work still waiting for an answer is dropped.
    delivery: Option<Delivery>,
    /// What the OS last answered when alerts were turned on, kept while they are off.
    permission: Option<Result<(), DeliveryError>>,
    test: Option<TestOutcome>,
    /// Changes at each toggle: work started under an older value is cancelled.
    session: Arc<AtomicU64>,
    /// The OS has not answered the permission request yet, so nothing can be sent.
    awaiting_permission: bool,
    /// What arose meanwhile, oldest first and at most [`MAX_HELD`].
    held: VecDeque<Notification>,
    /// The number of the newest automatic recording start announced, or seen before this center
    /// was made ([`ClustersModel::auto_recordings`]).
    announced: u64,
    next_suppression_expiry: Option<Timestamp>,
    note: Option<&'static str>,
    /// Where the inbox is saved. `None` keeps it for this run only.
    history: Option<IncidentStore>,
    /// What was last handed to be saved, and its revision.
    saved: Vec<Incident>,
    revision: u64,
    /// The coverage-loss grace last taken from the settings, applied again only when it changes.
    coverage_loss_after: Option<SignedDuration>,
    _note: Task<()>,
    _tasks: Vec<Task<()>>,
    _observe: [Subscription; 2],
}

/// The object an alert is about, as the workspace opens it once it knows the cluster's server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AlertObject {
    /// As `OpenObject` takes a kind: `pods`, or `Kind.group` for a controller.
    pub kind: String,
    pub namespace: Option<String>,
    pub name: String,
}

/// Where an opened alert goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AlertGoal {
    /// The cluster's overview, which lists its problems.
    Overview,
    /// Home, which lists the problems of every cluster.
    Fleet,
    /// The object the alert is about, with its detail shown.
    Object(AlertObject),
}

impl AlertGoal {
    /// What opening an alert about `event` shows. An alert about one object shows the object;
    /// one about many shows the list of problems.
    pub fn of(event: &AlertEvent) -> Self {
        match event {
            AlertEvent::Raised(alert) | AlertEvent::Resolved(alert) => {
                Self::Object(object_of(&alert.key.subject))
            }
            AlertEvent::FleetSummary(_) => Self::Fleet,
            AlertEvent::Summary(_)
            | AlertEvent::ClusterUnavailable { .. }
            | AlertEvent::ClusterAvailable { .. } => Self::Overview,
        }
    }
}

/// The object an alert group is keyed by: the workload for a workload's pods, else the object.
fn object_of(subject: &AlertSubject) -> AlertObject {
    let (kind, namespace, name) = match subject {
        AlertSubject::Workload { namespace, owner } => {
            // The core group is `v1`, as an event names its kind.
            let group = if owner.group.is_empty() {
                "v1"
            } else {
                &owner.group
            };
            (
                format!("{}.{group}", owner.kind),
                namespace.as_str(),
                owner.name.as_str(),
            )
        }
        AlertSubject::Pod { namespace, name } => {
            ("pods".to_owned(), namespace.as_str(), name.as_str())
        }
        AlertSubject::Job { namespace, name } => {
            ("jobs".to_owned(), namespace.as_str(), name.as_str())
        }
        AlertSubject::Node { name } => ("nodes".to_owned(), "", name.as_str()),
        AlertSubject::GitOps {
            kind,
            namespace,
            name,
        } => (
            kind.qualified_plural().to_owned(),
            namespace.as_str(),
            name.as_str(),
        ),
        AlertSubject::HelmRelease { namespace, name } => (
            HELM_RELEASES_KIND.to_owned(),
            namespace.as_str(),
            name.as_str(),
        ),
        AlertSubject::Scaler {
            scaler,
            namespace,
            name,
        } => (
            scaler.qualified_plural().to_owned(),
            namespace.as_str(),
            name.as_str(),
        ),
        AlertSubject::ExternalSecrets {
            kind,
            namespace,
            name,
        } => (
            kind.qualified_plural().to_owned(),
            namespace.as_deref().unwrap_or_default(),
            name.as_str(),
        ),
    };
    AlertObject {
        kind,
        namespace: (!namespace.is_empty()).then(|| namespace.to_owned()),
        name: name.to_owned(),
    }
}

/// What an opened alert asks the workspace to show, once it is on `context`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AlertOverview {
    pub context: String,
    pub generation: u64,
    pub goal: AlertGoal,
}

/// An alert's object being opened, until the detail shows it or it proves gone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Following {
    pub context: String,
    pub generation: u64,
    pub object: AlertObject,
    /// Checks made so far, one a second: a wait that never ends is given up.
    pub checks: u32,
    /// The navigation count once the object's list was open. A later one is the person's own.
    pub opened_at: Option<u64>,
}

/// How long the object of an alert is waited for.
const FOLLOW_CHECKS: u32 = 45;

/// What the workspace saw of the object an alert opened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Followed {
    /// Still being opened. Holds the navigation count once its list is open.
    Waiting(Option<u64>),
    /// Its detail is on screen, or the person went elsewhere.
    Over,
    /// The cluster listed in full and the object is not there.
    Gone(String),
}

/// What follows a successful activation.
enum AfterActivation {
    Show(AlertGoal),
    /// The prompt is built only then, from the settings as saved by that time.
    CopyPrompt(Box<RecentAlert>),
}

/// The app's [`AlertCenter`].
pub struct Alerts(pub Entity<AlertCenter>);

/// [`AlertTracker::problem_alert`] in the app's inbox, if alerts are installed.
pub(in crate::ui) fn problem_alert(
    cx: &App,
    cluster: &str,
    server: &str,
    key: &AlertKey,
) -> Option<(String, bool)> {
    let center = cx.try_global::<Alerts>()?;
    center
        .0
        .read(cx)
        .tracker
        .problem_alert(cluster, server, key)
}

impl Global for Alerts {}

impl AlertCenter {
    /// A center that keeps its inbox for this run only.
    #[cfg(test)]
    pub fn new(
        model: Entity<ClustersModel>,
        sender: Arc<dyn NotificationSender>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::with_history(model, sender, None, cx)
    }

    pub fn with_history(
        model: Entity<ClustersModel>,
        sender: Arc<dyn NotificationSender>,
        history: Option<IncidentStore>,
        cx: &mut Context<Self>,
    ) -> Self {
        let run = format!(
            "{}-{}",
            std::process::id(),
            Timestamp::now().as_millisecond()
        );
        let observe = cx.observe(&model, |this, model, cx| {
            // At once, and with alerts off too: no pass may come to clear a removed context.
            let clusters = &model.read(cx).clusters;
            let purged = this.tracker.purge_removed(|id| {
                let summary = clusters.iter().find(|c| c.info.name == id)?;
                Some(summary.info.server.as_deref())
            });
            // Nothing is sent for a context that left kubeconfig.
            this.held
                .retain(|n| clusters.iter().any(|c| *c.info.name == *n.cluster));
            let listed = this.resume(cx);
            if listed {
                this.link_recordings(cx);
            }
            if purged || listed {
                cx.notify();
            }
            this.sync_enabled(cx);
            this.announce_recordings(cx);
        });
        let announced = (model.read(cx).auto_recordings.back()).map_or(0, |(number, _)| *number);
        let mut updates = model.read(cx).core().telemetry_updates();
        let on_change = cx.spawn(async move |this, cx| {
            while updates.changed().await {
                if this.update(cx, |this, cx| this.pass(cx)).is_err() {
                    return;
                }
                cx.background_executor().timer(PASS_GAP).await;
            }
        });
        let on_timer = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(PASS_EVERY).await;
                if this.update(cx, |this, cx| this.pass(cx)).is_err() {
                    return;
                }
            }
        });
        // Every change to the inbox notifies, so this saves each of them.
        let save = cx.observe_self(Self::persist);
        // Small and bounded, so read before the first window shows the badge.
        let saved = history.as_ref().map_or_else(Vec::new, IncidentStore::load);
        let mut tracker = AlertTracker::new(run);
        tracker.restore(saved.clone());
        let mut this = Self {
            model,
            sender,
            tracker,
            enabled: false,
            global: false,
            exceptions: 0,
            muted: Arc::default(),
            overview: None,
            following: None,
            activating: Vec::new(),
            delivery: None,
            permission: None,
            test: None,
            session: Arc::new(AtomicU64::new(0)),
            awaiting_permission: false,
            held: VecDeque::new(),
            announced,
            next_suppression_expiry: None,
            note: None,
            history,
            saved,
            revision: 0,
            coverage_loss_after: None,
            _note: Task::ready(()),
            _tasks: vec![on_change, on_timer],
            _observe: [observe, save],
        };
        if this.resume(cx) {
            this.link_recordings(cx);
        }
        this.sync_enabled(cx);
        this
    }

    /// Lists what the history holds for the contexts the model shows now.
    fn resume(&mut self, cx: &mut Context<Self>) -> bool {
        let clusters = &self.model.read(cx).clusters;
        self.tracker.resume(Timestamp::now(), |id| {
            let summary = clusters.iter().find(|c| c.info.name == id)?;
            Some(AlertOrigin::of(summary))
        })
    }

    /// Saves the history off the UI thread if it changed.
    fn persist(&mut self, cx: &mut Context<Self>) {
        let incidents = self.tracker.incidents();
        if incidents != self.saved {
            // Carry the lifecycle forward when the earliest event later ages out.
            let histories: HashMap<_, _> = incidents
                .iter()
                .map(|i| (i.id.as_str(), i.history))
                .collect();
            for alert in &mut self.tracker.recent {
                if let Some(history) = histories.get(alert.id.as_str()) {
                    alert.history = *history;
                }
            }
            self.save(incidents, cx).detach();
        }
    }

    /// The save on the way out. After any save of this run it writes again, as that one may
    /// still be on its way to the disk when the process ends.
    fn save_on_quit(&mut self, cx: &mut Context<Self>) -> Task<()> {
        let incidents = self.tracker.incidents();
        if self.revision == 0 && incidents == self.saved {
            return Task::ready(());
        }
        self.save(incidents, cx)
    }

    fn save(&mut self, incidents: Vec<Incident>, cx: &mut Context<Self>) -> Task<()> {
        let Some(store) = self.history.clone() else {
            return Task::ready(());
        };
        self.saved.clone_from(&incidents);
        self.revision += 1;
        let revision = self.revision;
        cx.background_spawn(async move {
            if let Err(error) = store.save(revision, incidents) {
                tracing::warn!(
                    "the incident history was not saved: {}",
                    error.safe_reason()
                );
            }
        })
    }

    /// Follows the setting. Turning on asks the OS for permission and reports its answer.
    fn sync_enabled(&mut self, cx: &mut Context<Self>) {
        let model = self.model.read(cx);
        let readable = model.settings_error.is_none();
        let delay = model
            .settings
            .coverage_loss_after()
            .unwrap_or_else(|| AlertConfig::default().coverage_loss_after);
        if self.coverage_loss_after != Some(delay) {
            self.coverage_loss_after = Some(delay);
            self.tracker.engine.set_coverage_loss_after(delay);
            self.tracker.quiet_engine.set_coverage_loss_after(delay);
        }
        let watching = model.any_kept_watching();
        let global = model.settings.global_alerts_while(watching).is_on() && readable;
        let muted: HashSet<String> = model
            .clusters
            .iter()
            .filter(|c| {
                !readable
                    || !model.settings.alerts_on_while(
                        &c.info.name,
                        c.info.server.as_deref(),
                        watching,
                    )
            })
            .map(|c| c.info.name.clone())
            .collect();
        let enabled = global || (readable && muted.len() < model.clusters.len());
        let exceptions = if !readable {
            0
        } else if global {
            muted.len()
        } else {
            model.clusters.len() - muted.len()
        };
        if global != self.global || exceptions != self.exceptions {
            self.exceptions = exceptions;
            self.global = global;
            cx.notify();
        }
        let (newly_muted, back_on) = self.muted.lock().expect("the muted set").set(muted);
        if back_on || !newly_muted.is_empty() {
            cx.notify();
        }
        for cluster in &newly_muted {
            self.tracker.cancel_pending(cluster);
            self.held.retain(|n| &*n.cluster != cluster.as_str());
        }
        if enabled == self.enabled {
            // Its baseline is what it shows now, so a failure after this still alerts.
            if back_on {
                self.pass(cx);
            }
            return;
        }
        self.enabled = enabled;
        let session = self.session.fetch_add(1, Ordering::SeqCst) + 1;
        self.held.clear();
        self.awaiting_permission = enabled;
        // Only what never got an answer goes. The last real result and the permission answer stay.
        if matches!(
            self.delivery,
            Some(Delivery::Sending | Delivery::AwaitingPermission)
        ) {
            self.delivery = None;
        }
        cx.notify();
        if !enabled {
            return;
        }
        let sender = Arc::clone(&self.sender);
        cx.spawn(async move |this, cx| {
            let answer = cx.background_spawn(async move { sender.prepare() }).await;
            let _ = this.update(cx, |this, cx| {
                if this.session.load(Ordering::SeqCst) == session {
                    this.permission_answered(answer, cx);
                }
            });
        })
        .detach();
        self.pass(cx);
    }

    /// Sends what waited for the permission prompt, or records why it cannot be sent.
    fn permission_answered(&mut self, answer: Result<(), DeliveryError>, cx: &mut Context<Self>) {
        self.awaiting_permission = false;
        // What waited is sent even if its inbox entry was evicted meanwhile: the inbox is a
        // list of what happened, not the queue of what is still to be delivered.
        let held: Vec<Notification> = self.held.drain(..).collect();
        // A refusal shown for the permission goes once the permission is granted.
        if let Some(Err(old)) = self.permission.take()
            && self.delivery == Some(Delivery::Refused(old))
            && answer.is_ok()
        {
            self.delivery = None;
        }
        self.permission = Some(answer.clone());
        match answer {
            Ok(()) if held.is_empty() => {}
            Ok(()) => {
                for notification in &held {
                    self.tracker.delivered(&notification.tag, Delivery::Sending);
                }
                self.submit(held, cx);
            }
            Err(error) => {
                for notification in &held {
                    self.tracker
                        .delivered(&notification.tag, Delivery::Refused(error.clone()));
                }
                self.delivery = Some(Delivery::Refused(error));
            }
        }
        cx.notify();
    }

    /// One pass over every cluster. Reads only what the feeds and the model already hold.
    pub fn pass(&mut self, cx: &mut Context<Self>) {
        let model = self.model.read(cx);
        let names = model.names();
        let core = model.core();
        let feeds: Vec<_> = model
            .clusters
            .iter()
            .map(|summary| core.telemetry(&summary.info.name))
            .collect();
        let labels: Vec<(&str, String)> = model
            .clusters
            .iter()
            .map(|summary| {
                let id = summary.info.name.as_str();
                (id, names.with_real(id))
            })
            .collect();
        let labels = distinct_labels(&labels);
        let inputs: Vec<TrackerInput<'_>> = model
            .clusters
            .iter()
            .zip(&feeds)
            .zip(labels)
            .map(|((summary, feed), label)| {
                let id = summary.info.name.as_str();
                let slot = verified_discovery(model.discovery.get(id), summary.generation);
                let on = model.settings.alerts_on_while(
                    id,
                    summary.info.server.as_deref(),
                    model.any_kept_watching(),
                );
                let view = model.keep_watching(id);
                let watching = !summary.paused && kept_watching(view);
                let reading = kept_reading(
                    view.map(|view| view.status),
                    watching,
                    feed_reading(summary, feed.as_ref(), slot),
                );
                TrackerInput {
                    cluster: Arc::from(id),
                    origin: AlertOrigin::of(summary),
                    label,
                    reading,
                    watching,
                    deliver: on && self.enabled,
                }
            })
            .collect();
        let before = self.tracker.inbox_version();
        let now = Timestamp::now();
        let next_expiry = core
            .problem_suppressions()
            .iter()
            .map(|rule| rule.expires_at)
            .min();
        let rules_changed = self.next_suppression_expiry != next_expiry;
        self.next_suppression_expiry = next_expiry;
        let expired = self.tracker.expire_snoozes(now);
        let notifications = self.tracker.observe(&inputs, now);
        drop(inputs);
        if self.tracker.next != before.0 {
            self.link_recordings(cx);
        }
        self.held.retain(|n| {
            !self
                .tracker
                .find(&n.tag)
                .is_some_and(|entry| matches!(entry.delivery, Delivery::Cancelled))
        });
        // What is posted as a notification also goes to the webhooks with consent (#1303).
        super::alert_webhook::forward(&self.tracker.take_outbox(), now, cx);
        // The badge and the list follow the inbox, which changes even when nothing is sent.
        if rules_changed || expired || self.tracker.inbox_version() != before {
            cx.notify();
        }
        if notifications.is_empty() {
            return;
        }
        if self.awaiting_permission {
            for notification in notifications {
                self.tracker
                    .delivered(&notification.tag, Delivery::AwaitingPermission);
                self.hold(notification);
            }
            self.delivery = Some(Delivery::AwaitingPermission);
            cx.notify();
            return;
        }
        self.submit(notifications, cx);
    }

    /// Use the same local recording window and target checks as Home. Either
    /// the alert or the recording may arrive first.
    fn link_recordings(&self, cx: &mut Context<Self>) {
        if !self
            .tracker
            .recent
            .iter()
            .any(|r| r.recording.is_none() && incident_history::workload(&r.event).is_some())
        {
            return;
        }
        let read = self.model.read(cx).core().list_recordings();
        cx.spawn(async move |this, cx| {
            let Ok(recordings) = read.await else { return };
            let _ = this.update(cx, |center, cx| {
                if center.tracker.link_recordings(&recordings) {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Announces each recording started by itself on trouble since the last call, once, as an
    /// alert is sent: only while alerts are on for its cluster, and held while the OS is asked
    /// for permission. With alerts off for its cluster nothing is sent, as for a muted alert;
    /// the recording itself is kept and listed in Recordings, which is its record.
    fn announce_recordings(&mut self, cx: &mut Context<Self>) {
        let model = self.model.read(cx);
        let fresh: Vec<_> = (model.auto_recordings.iter())
            .filter(|(number, _)| *number > self.announced)
            .collect();
        let Some((newest, _)) = fresh.last() else {
            return;
        };
        self.announced = *newest;
        let names = model.names();
        let watching = model.any_kept_watching();
        let notifications: Vec<Notification> = fresh
            .iter()
            .filter_map(|(_, started)| {
                let summary = (model.clusters.iter()).find(|c| c.info.name == started.cluster)?;
                let server = summary.info.server.as_deref();
                let on = model
                    .settings
                    .alerts_on_while(&started.cluster, server, watching);
                (on && self.enabled).then(|| {
                    Notification::recording_started(started, &names.with_real(&started.cluster))
                })
            })
            .collect();
        self.link_recordings(cx);
        if notifications.is_empty() {
            return;
        }
        if self.awaiting_permission {
            for notification in notifications {
                self.hold(notification);
            }
            return;
        }
        self.submit(notifications, cx);
    }

    /// Keeps `notification` until the OS answers the permission prompt. The oldest gives way
    /// once [`MAX_HELD`] wait, and says it was never sent.
    fn hold(&mut self, notification: Notification) {
        if self.held.len() == MAX_HELD
            && let Some(oldest) = self.held.pop_front()
        {
            self.tracker.delivered(&oldest.tag, Delivery::Dropped);
        }
        self.held.push_back(notification);
    }

    fn send_test_notification(&mut self, cx: &mut Context<Self>) {
        if matches!(self.test, Some(TestOutcome::Sending)) {
            return;
        }
        self.test = Some(TestOutcome::Sending);
        cx.notify();
        let notification = Notification {
            title: "Flint test notification".to_owned(),
            body: "This is only a test. It does not report on your clusters.".to_owned(),
            cluster: Arc::from(""),
            tag: TEST_TAG.to_owned(),
        };
        let sender = Arc::clone(&self.sender);
        cx.spawn(async move |this, cx| {
            let result = cx
                // Never `prepare`: it asks the OS for permission, and only turning alerts on does.
                .background_spawn(async move { sender.send(&notification) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.test = Some(TestOutcome::Answered(result));
                cx.notify();
            });
        })
        .detach();
    }

    /// Sends a batch off the UI thread. Turning alerts off stops it before its next notification,
    /// and whatever it was still doing then is not reported.
    fn submit(&mut self, notifications: Vec<Notification>, cx: &mut Context<Self>) {
        self.delivery = Some(Delivery::Sending);
        cx.notify();
        let sender = Arc::clone(&self.sender);
        let session = Arc::clone(&self.session);
        let started = session.load(Ordering::SeqCst);
        let muted = Arc::clone(&self.muted);
        let since = muted.lock().expect("the muted set").turned_off.clone();
        cx.spawn(async move |this, cx| {
            let answers = cx
                .background_spawn(async move {
                    send_batch(
                        &*sender,
                        &notifications,
                        || session.load(Ordering::SeqCst) == started,
                        |cluster| muted.lock().expect("the muted set").blocks(cluster, &since),
                    )
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.session.load(Ordering::SeqCst) != started {
                    return;
                }
                if answers.is_empty() && this.delivery == Some(Delivery::Sending) {
                    this.delivery = None;
                }
                for (tag, answer) in answers {
                    let delivery = match answer {
                        Ok(()) => Delivery::Accepted,
                        Err(error) => Delivery::Refused(error),
                    };
                    this.tracker.delivered(&tag, delivery.clone());
                    this.delivery = Some(delivery);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The alert's cluster if it is still the one that raised it. Otherwise shows why not.
    fn checked_cluster(&self, tag: &str, cx: &mut Context<Self>) -> Option<(RecentAlert, String)> {
        let Some(mut recent) = self.tracker.find(tag).cloned() else {
            self.refuse("This alert is no longer available.".to_owned(), cx);
            return None;
        };
        let context = recent.notification.cluster.to_string();
        let model = self.model.read(cx);
        // The copy acted on from here is pinned to the context as it is at this click.
        recent.origin = recent.origin_now(&model.clusters);
        recent.earlier_run = false;
        let label = model.names().exact(&context);
        match check_origin(&context, &recent.origin, &model.clusters, &label) {
            Ok(_) => Some((recent, context)),
            Err(why) => {
                self.refuse(why, cx);
                None
            }
        }
    }

    fn refuse(&self, why: String, cx: &mut Context<Self>) {
        self.model.update(cx, |model, cx| {
            model.last_error = Some(why);
            cx.notify();
        });
    }

    /// Opens what the alert is about: the object, or the list of problems for an alert about
    /// many. The cluster is the one that raised it, by its exact context. A summary of several
    /// clusters opens Home and selects none, so it connects nothing.
    pub fn open(&mut self, tag: &str, cx: &mut Context<Self>) {
        let goal = self
            .tracker
            .find(tag)
            .map(|recent| AlertGoal::of(&recent.event));
        if goal == Some(AlertGoal::Fleet) {
            self.following = None;
            self.overview = Some(AlertOverview {
                context: String::new(),
                generation: 0,
                goal: AlertGoal::Fleet,
            });
            cx.notify();
            return;
        }
        if let Some((recent, context)) = self.checked_cluster(tag, cx) {
            let goal = AlertGoal::of(&recent.event);
            self.activate_asking(recent, context, AfterActivation::Show(goal), cx);
        }
    }

    /// [`Self::activate`], asking first in the window when that would end port forwards (#1086).
    /// Cancel leaves everything as it was. Confirming activates then, under the same pinned
    /// checks as an unasked click. Asked once the click's own update is over: a click or the
    /// palette holds the window, which the question needs. When the window cannot be asked,
    /// nothing switches and the notice says why.
    fn activate_asking(
        &mut self,
        recent: RecentAlert,
        context: String,
        after: AfterActivation,
        cx: &mut Context<Self>,
    ) {
        let center = cx.weak_entity();
        // A navigation after the click makes an unasked click stale, as if it had gone at once.
        let clicked = self.model.read(cx).navigation_epoch;
        // Taken once: by the confirmed question, or when nothing asks.
        let pending = Rc::new(RefCell::new(Some(after)));
        let origin = recent.origin.clone();
        // With the navigation the click counts from: the click's own, or a confirmation's.
        let go = {
            let (center, context) = (center.clone(), context.clone());
            Rc::new(move |cx: &mut App, at: Option<u64>| {
                let Some(after) = pending.borrow_mut().take() else {
                    return;
                };
                forwards::expect_alert_switch(&context, cx);
                let (origin, context) = (origin.clone(), context.clone());
                let _ = center.update(cx, |center, cx| {
                    let at = at.unwrap_or(center.model.read(cx).navigation_epoch);
                    center.activate(&origin, context, after, at, cx)
                });
            })
        };
        let confirmed: Rc<dyn Fn(&mut App)> = {
            let go = go.clone();
            Rc::new(move |cx: &mut App| go(cx, None))
        };
        cx.defer(
            move |cx| match forwards::alert_switch(&context, cx, confirmed) {
                AlertSwitch::Go => go(cx, Some(clicked)),
                AlertSwitch::Asked => {}
                AlertSwitch::Refused(why) => {
                    let _ = center.update(cx, |center, cx| center.refuse(why, cx));
                }
            },
        );
    }

    /// The object being opened for an alert, if any.
    pub fn following(&self) -> Option<&Following> {
        self.following.as_ref()
    }

    /// Starts following `object`, which the workspace has asked to open.
    pub(in crate::ui) fn follow(&mut self, wanted: &AlertOverview, object: AlertObject) {
        self.following = Some(Following {
            context: wanted.context.clone(),
            generation: wanted.generation,
            object,
            checks: 0,
            opened_at: None,
        });
    }

    /// What the workspace saw of the followed object. A gone one is said, and the cluster's
    /// overview shown in its place.
    /// Returns whether it gave up waiting: the workspace then drops the open it still holds.
    pub(in crate::ui) fn followed(&mut self, seen: Followed, cx: &mut Context<Self>) -> bool {
        let Some(following) = self.following.as_mut() else {
            return false;
        };
        following.checks += 1;
        match seen {
            Followed::Waiting(opened_at) if following.checks < FOLLOW_CHECKS => {
                following.opened_at = following.opened_at.or(opened_at);
            }
            Followed::Waiting(_) => {
                self.following = None;
                self.refuse(
                    "The alert's object did not open in time, so it was not opened.".to_owned(),
                    cx,
                );
                return true;
            }
            Followed::Over => self.following = None,
            Followed::Gone(text) => {
                let following = self.following.take().expect("checked above");
                self.refuse(format!("{text} Showing the cluster's overview."), cx);
                self.overview = Some(AlertOverview {
                    context: following.context,
                    generation: following.generation,
                    goal: AlertGoal::Overview,
                });
                cx.notify();
            }
        }
        false
    }

    /// The overview waiting for the workspace, if any.
    pub fn wanted_overview(&self) -> Option<&AlertOverview> {
        self.overview.as_ref()
    }

    /// Whether a click activating `context` is still out after the person navigated
    /// (`epoch` is the navigation count now): the cluster it moves to is no one's choice, and
    /// its answer asks for the earlier selection again.
    pub fn cancelled_activation_of(&self, context: &str, epoch: u64) -> bool {
        self.activating
            .iter()
            .any(|(cluster, at)| cluster == context && *at != epoch)
    }

    /// The workspace showed the overview, or moved to another cluster first.
    pub fn clear_overview(&mut self) {
        self.overview = None;
    }

    /// Records a summary alert raised by `context` as listed now, and returns its tag.
    #[cfg(test)]
    pub(in crate::ui) fn summary_alert_for_test(&mut self, context: &str, cx: &App) -> String {
        let summary = self
            .model
            .read(cx)
            .clusters
            .iter()
            .find(|c| c.info.name == context)
            .expect("the cluster is listed")
            .clone();
        let event = AlertEvent::Summary(flint_core::alerts::AlertSummary {
            cluster: Arc::from(context),
            new: 1,
            resolved: 0,
            untracked: 0,
            highest: None,
        });
        let input = TrackerInput {
            cluster: Arc::from(context),
            origin: AlertOrigin::of(&summary),
            label: context.to_owned(),
            reading: Reading::NotWatched,
            watching: false,
            deliver: false,
        };
        self.tracker.record(event, &input, Timestamp::now()).tag
    }

    #[cfg(test)]
    pub(in crate::ui) fn want_overview(&mut self, context: &str, generation: u64) {
        self.want(context, generation, AlertGoal::Overview);
    }

    #[cfg(test)]
    pub(in crate::ui) fn want(&mut self, context: &str, generation: u64, goal: AlertGoal) {
        self.overview = Some(AlertOverview {
            context: context.to_owned(),
            generation,
            goal,
        });
    }

    /// Has the core activate `context` if it still is `origin`, and only then does `after`.
    /// `epoch` is the navigation the click counts from: one after it makes the click stale.
    fn activate(
        &mut self,
        origin: &AlertOrigin,
        context: String,
        after: AfterActivation,
        epoch: u64,
        cx: &mut Context<Self>,
    ) {
        self.overview = None;
        self.following = None;
        let prompt = matches!(after, AfterActivation::CopyPrompt(_));
        let label = self.model.read(cx).names().exact(&context);
        // A person's navigation after this click makes it stale: its answer moves nothing.
        let before = self.model.read(cx).active_cluster().map(|c| PickedCluster {
            name: c.info.name.clone(),
            pin: c.read_pin(),
            generation: c.generation,
            at: epoch,
        });
        let goal = match &after {
            AfterActivation::Show(goal) => goal.clone(),
            AfterActivation::CopyPrompt(_) => AlertGoal::Overview,
        };
        let overview = AlertOverview {
            context: context.clone(),
            generation: origin.generation,
            goal,
        };
        let answer = self.model.update(cx, |model, _| {
            model.activate_pinned(&context, origin.pin.clone(), origin.generation)
        });
        self.activating.push((context.clone(), epoch));
        cx.spawn(async move |this, cx| {
            let answer = answer.await;
            let _ = this.update(cx, |this, cx| match answer {
                Ok(()) if this.model.read(cx).navigation_epoch != epoch => {
                    // The entry stays until the selection is restored: the cluster the click
                    // moved to must not take the open set with it meanwhile.
                    this.restore_selection(&context, epoch, before, cx)
                }
                Ok(()) => {
                    this.settle_activation(&context, epoch);
                    match after {
                        AfterActivation::Show(_) => {
                            this.overview = Some(overview);
                            cx.notify();
                        }
                        AfterActivation::CopyPrompt(recent) => this.copy_prompt(*recent, cx),
                    }
                }
                Err(refused) => {
                    this.settle_activation(&context, epoch);
                    // Refused: it ends no forward after all.
                    forwards::withdraw_alert_switch(&context, cx);
                    this.refuse(refusal_text(refused, &label, prompt), cx)
                }
            });
        })
        .detach();
    }

    /// The click on `context` made at `epoch` is answered, and anything it moved is settled.
    fn settle_activation(&mut self, context: &str, epoch: u64) {
        if let Some(at) = self
            .activating
            .iter()
            .position(|(cluster, at)| cluster == context && *at == epoch)
        {
            self.activating.remove(at);
        }
    }

    /// The person navigated after the click, so the activation it asked for must not stand: asks
    /// again, pinned, for the cluster they last picked since, or else the one that was active at
    /// the click. The pin is the one they saw, so a cluster that was disconnected, replaced or
    /// paused meanwhile is not selected, and nothing here connects anything.
    fn restore_selection(
        &mut self,
        moved_to: &str,
        epoch: u64,
        before: Option<PickedCluster>,
        cx: &mut Context<Self>,
    ) {
        let picked = self
            .model
            .read(cx)
            .picked
            .clone()
            .filter(|picked| picked.at > epoch);
        let Some(back) = picked.or(before).filter(|back| back.name != moved_to) else {
            self.settle_activation(moved_to, epoch);
            return;
        };
        let answer = self.model.update(cx, |model, _| {
            model.activate_pinned(&back.name, back.pin, back.generation)
        });
        let moved_to = moved_to.to_owned();
        cx.spawn(async move |this, cx| {
            if let Err(error) = answer.await {
                tracing::warn!(?error, "the selection was not restored after an alert");
            }
            let _ = this.update(cx, |this, _| this.settle_activation(&moved_to, epoch));
        })
        .detach();
    }

    /// The prompt for `recent`, or why Investigate is unavailable. Checks the alert's identity as
    /// it is now, so the menu and the click cannot disagree.
    fn investigation(&self, recent: &RecentAlert, cx: &App) -> Result<String, String> {
        let model = self.model.read(cx);
        investigation_in(recent, model, &model.names())
    }

    pub(in crate::ui) fn view_count(&self) -> usize {
        self.tracker.unacknowledged_count()
    }

    /// The inbox, by cluster, with the cluster names built once for every alert in it.
    fn inbox(
        &self,
        sets: &[flint_core::cluster_sets::ClusterSet],
        recordings: &[flint_core::recordings::RecordingSummary],
        cx: &App,
    ) -> Vec<inbox::Group> {
        let model = self.model.read(cx);
        let names = model.names();
        let (now, zone) = (Timestamp::now(), jiff::tz::TimeZone::system());
        let rows = self.tracker.recent().map(|alert| {
            let investigate = investigation_in(alert, model, &names).map(drop);

            let source = match &alert.event {
                AlertEvent::FleetSummary(_) => inbox::Source::Fleet,
                _ => source_of(alert, &model.clusters),
            };
            let mut row = inbox::Row::of(alert, investigate, now, &zone);
            row.replay =
                super::since_last_looked::matching_recording(alert, recordings).map(|id| {
                    super::registry::OpenRecording {
                        id: id.0,
                        at_ms: Some(alert.at.as_millisecond()),
                    }
                });
            if let inbox::Source::Cluster(context) = &source
                && let Some(server) = &alert.origin.pin.server
            {
                row.sets = sets
                    .iter()
                    .filter(|set| set.members.iter().any(|pin| pin.matches(context, server)))
                    .map(|set| set.name.clone())
                    .collect();
            }
            (source, row)
        });
        inbox::group(rows, |source| match source {
            inbox::Source::Fleet => inbox::FLEET_LABEL.to_owned(),
            inbox::Source::Cluster(context) => names.exact(context),
            inbox::Source::Changed { context, .. } => {
                format!("{} (changed since raised)", names.exact(context))
            }
        })
    }

    /// Copies `recent`'s prompt if the alert's identity still allows it.
    fn copy_prompt(&mut self, recent: RecentAlert, cx: &mut Context<Self>) {
        match self.investigation(&recent, cx) {
            Ok(prompt) => {
                cx.write_to_clipboard(ClipboardItem::new_string(prompt));
                self.show_note("Prompt copied", cx);
            }
            Err(why) => self.refuse(why, cx),
        }
    }

    /// Opens the alert's cluster and copies a read-only prompt, when the alert's names allow one.
    pub fn investigate(&mut self, tag: &str, cx: &mut Context<Self>) {
        let Some((recent, context)) = self.checked_cluster(tag, cx) else {
            return;
        };
        match self.investigation(&recent, cx) {
            Ok(_) => {
                let after = AfterActivation::CopyPrompt(Box::new(recent.clone()));
                self.activate_asking(recent, context, after, cx);
            }
            Err(why) => self.refuse(why, cx),
        }
    }

    /// Saves `cluster`'s own alert choice, for the server it points at now.
    fn set_cluster_choice(
        &mut self,
        cluster: &str,
        choice: ClusterAlertChoice,
        cx: &mut Context<Self>,
    ) {
        let server = self
            .model
            .read(cx)
            .clusters
            .iter()
            .find(|c| c.info.name == cluster)
            .and_then(|c| c.info.server.clone());
        let Some(server) = server else {
            self.refuse(
                "This cluster has no API server, so it cannot have its own alert setting."
                    .to_owned(),
                cx,
            );
            return;
        };
        let cluster = cluster.to_owned();
        self.model.update(cx, |model, _| {
            model.set_cluster_alerts(cluster, server, choice.stored());
        });
    }

    fn show_note(&mut self, note: &'static str, cx: &mut Context<Self>) {
        self.note = Some(note);
        cx.notify();
        self._note = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(NOTE_TIME).await;
            let _ = this.update(cx, |this, cx| {
                this.note = None;
                cx.notify();
            });
        });
    }

    /// What `cluster`'s newest alert of this run says, if it was raised by the cluster as it is
    /// defined now. A summary over several clusters belongs to none of them.
    pub(in crate::ui) fn latest_alert(&self, cluster: &ClusterSummary) -> Option<String> {
        self.tracker
            .recent()
            .filter(|r| !r.earlier_run && !matches!(r.event, AlertEvent::FleetSummary(_)))
            .find(|r| *r.notification.cluster == *cluster.info.name && r.origin.holds(cluster))
            .map(|r| r.notification.body.clone())
    }

    /// Every incident currently in the inbox, newest first (current run and earlier runs).
    pub(in crate::ui) fn recent_alerts(&self) -> impl Iterator<Item = &RecentAlert> {
        self.tracker.recent()
    }

    #[cfg(any(test, feature = "automation"))]
    pub fn view_state(&self) -> AlertsState {
        AlertsState {
            enabled: self.enabled,
            unacknowledged: self.tracker.unacknowledged_count(),
            muted: {
                let shared = self.muted.lock().expect("the muted set");
                let mut muted: Vec<String> = shared.now.iter().cloned().collect();
                muted.sort();
                muted
            },
            delivery: self.delivery.as_ref().map_or("none", Delivery::state),
            checked: self.tracker.checked.iter().map(|c| c.to_string()).collect(),
            recent: self
                .tracker
                .recent()
                .map(|r| AlertRowState {
                    tag: r.notification.tag.clone(),
                    cluster: r.notification.cluster.to_string(),
                    title: r.notification.title.clone(),
                    body: r.notification.body.clone(),
                    delivery: r.delivery.state(),
                    acknowledged: r.acknowledged,
                    snoozed: r.snoozed_until.is_some(),
                    at: r.at.to_string(),
                    earlier_run: r.earlier_run,
                })
                .collect(),
        }
    }
}

/// Why the OS refused to deliver alerts, while they are on: what Settings > Alerts shows beside
/// the state, so it never claims alerts work when the OS said no. `None` in a window without a
/// running center, or when the OS has not refused.
pub fn refusal(cx: &App) -> Option<String> {
    let center = cx.try_global::<Alerts>()?.0.read(cx);
    match &center.delivery {
        Some(Delivery::Refused(error)) if center.global => Some(error.message()),
        _ => None,
    }
}

/// What Settings shows about delivery of real alerts.
pub fn delivery_status(cx: &App) -> Option<String> {
    let center = cx.try_global::<Alerts>()?.0.read(cx);
    Some(match (&center.delivery, &center.permission) {
        (Some(delivery), _) => delivery.text(),
        (None, Some(Ok(()))) => "Notifications are allowed. No alert notification has been sent yet."
            .to_owned(),
        (None, _) => "No alert notification has been sent yet. Send a test to check that notifications arrive."
            .to_owned(),
    })
}

/// What Settings shows about the most recent test notification.
pub fn test_status(cx: &App) -> Option<String> {
    let center = cx.try_global::<Alerts>()?.0.read(cx);
    Some(match center.test.as_ref()? {
        TestOutcome::Sending => "Sending a test notification…".to_owned(),
        TestOutcome::Answered(Ok(())) => format!("Test notification: {ACCEPTED_TEXT}"),
        TestOutcome::Answered(Err(error)) => format!("Test notification: {}", error.message()),
    })
}

const NO_VIEW: &str = "Alerts are unavailable in this view.";

/// The window Show Alerts acts in.
fn alerts_window(cx: &App) -> Option<AnyWindowHandle> {
    cx.active_window().or_else(|| cx.windows().first().copied())
}

/// The tray may have just reopened the window, before any buttons have rendered.
fn alerts_workspace(
    window: &mut Window,
    cx: &mut App,
) -> Result<Entity<super::workspace::Workspace>, &'static str> {
    if window.has_active_dialog(cx) {
        return Err("Close the open dialog to show alerts.");
    }
    super::closing::workspace(window, cx)
        .filter(|ws| ws.read(cx).can_open_alerts())
        .ok_or(NO_VIEW)
}

/// Opens the inbox, as Show Alerts does, for the tray.
pub(super) fn open_inbox(cx: &mut App) {
    show_alerts(&cx.global::<Alerts>().0.clone(), cx);
}

/// Shows the window and opens its inbox, or focuses the inbox when it is open already.
fn show_alerts(center: &Entity<AlertCenter>, cx: &mut App) {
    super::background::show_window(cx);
    let refused = match alerts_window(cx) {
        Some(window) => window
            .update(cx, |_, window, cx| {
                let workspace = alerts_workspace(window, cx)?;
                // Like the command palette, dismiss the popup before it loses focus.
                if window.context_stack().iter().any(|context| {
                    context.contains("PopupMenu") || context.contains("PopoverContent")
                }) && let Some(previous) = window.focused(cx)
                {
                    previous.dispatch_action(&Cancel, window, cx);
                }
                workspace.update(cx, |ws, cx| ws.open_alerts(window, cx));
                Ok(())
            })
            .unwrap_or(Err(NO_VIEW)),
        None => Err(NO_VIEW),
    };
    if let Err(why) = refused {
        center.update(cx, |center, cx| center.refuse(why.to_owned(), cx));
    }
}

/// A closed workspace can be reopened by Show Alerts.
pub(in crate::ui) fn can_show(cx: &mut App) -> bool {
    !cx.has_global::<Alerts>()
        || alerts_window(cx).is_none_or(|window| {
            window
                .update(cx, |_, window, cx| alerts_workspace(window, cx).is_ok())
                .unwrap_or(true)
        })
}

/// Starts notifications for the app and routes a click on one back to its alert.
pub fn install(model: &Entity<ClustersModel>, cx: &mut App) {
    let history = cx
        .try_global::<SettingsDir>()
        .map(|dir| IncidentStore::new(dir.0.clone()));
    install_full(model, platform_sender(), history, cx);
}

/// [`install`], sending through `sender` and keeping no history.
#[cfg(test)]
pub(in crate::ui) fn install_with(
    model: &Entity<ClustersModel>,
    sender: Arc<dyn NotificationSender>,
    cx: &mut App,
) {
    install_full(model, sender, None, cx);
}

/// [`install`], sending through `sender` and keeping the inbox in `history`.
pub(in crate::ui) fn install_full(
    model: &Entity<ClustersModel>,
    sender: Arc<dyn NotificationSender>,
    history: Option<IncidentStore>,
    cx: &mut App,
) {
    let center = cx.new(|cx| AlertCenter::with_history(model.clone(), sender, history, cx));
    cx.set_global(Alerts(center.clone()));
    let c = center.clone();
    cx.on_app_quit(move |cx| {
        let flush = QuitFlush::join(cx);
        let saving = c.update(cx, |center, cx| center.save_on_quit(cx));
        async move {
            saving.await;
            flush.finish().await;
        }
    })
    .detach();
    pending_threshold::install(model, cx);
    let toggle_model = model.clone();
    cx.on_action(move |_: &ToggleDesktopNotifications, cx| {
        toggle_model.update(cx, |model, _| {
            let enabled = model
                .settings
                .global_alerts_while(model.any_kept_watching())
                .is_on();
            model.set_desktop_notifications(!enabled);
        });
    });
    let c = center.clone();
    cx.on_action(move |_: &ShowAlerts, cx| {
        let center = c.clone();
        // The palette dispatches through the window. Focus it once dispatch finishes.
        cx.defer(move |cx| show_alerts(&center, cx));
    });
    let c = center.clone();
    cx.on_action(move |action: &AcknowledgeAlert, cx| {
        c.update(cx, |center, cx| {
            if center.tracker.acknowledge(&action.tag) {
                cx.notify();
            }
        });
    });
    let c = center.clone();
    cx.on_action(move |action: &AcknowledgeAlerts, cx| {
        c.update(cx, |center, cx| {
            let mut changed = false;
            for tag in &action.tags {
                if center.tracker.acknowledge(tag) {
                    changed = true;
                }
            }
            if changed {
                cx.notify();
            }
        });
    });
    let c = center.clone();
    cx.on_action(move |action: &SnoozeAlert, cx| {
        c.update(cx, |center, cx| {
            if center
                .tracker
                .snooze(&action.tag, Timestamp::now(), action.hours)
            {
                cx.notify();
            }
        });
    });
    let c = center.clone();
    cx.on_action(move |action: &UnsnoozeAlert, cx| {
        c.update(cx, |center, cx| {
            if center.tracker.unsnooze(&action.tag) {
                cx.notify();
            }
        });
    });
    let c = center.clone();
    cx.on_action(move |_: &SendTestNotification, cx| {
        c.update(cx, AlertCenter::send_test_notification);
        // Its answer shows in Settings > Alerts, so run from anywhere it brings that into view.
        cx.defer(|cx| {
            if let Some(window) = cx.windows().first().copied() {
                let _ = window.update(cx, |_, window, cx| {
                    window.dispatch_action(
                        Box::new(super::settings_view::ShowSettingsSection {
                            section: super::settings_view::Section::Alerts,
                        }),
                        cx,
                    );
                });
            }
        });
    });
    let c = center.clone();
    cx.on_action(move |action: &AcknowledgeAllAlerts, cx| {
        c.update(cx, |center, cx| {
            center.tracker.acknowledge_all(action);
            cx.notify();
        });
    });
    let c = center.clone();
    cx.on_action(move |action: &OpenAlert, cx| {
        c.update(cx, |center, cx| center.open(&action.tag, cx));
    });
    let c = center.clone();
    cx.on_action(move |action: &InvestigateAlert, cx| {
        c.update(cx, |center, cx| center.investigate(&action.tag, cx));
    });
    let c = center.clone();
    cx.on_action(move |action: &SetClusterAlerts, cx| {
        c.update(cx, |center, cx| {
            center.set_cluster_choice(&action.cluster, action.choice, cx);
        });
    });
    cx.on_system_notification_response(move |response, cx| {
        // A test notification only checks delivery: clicking it brings nothing forward.
        if response.tag == TEST_TAG {
            return;
        }
        // Flint may be running with no window while clusters are kept watching: `show_window`
        // opens a main window first, so opening the alert asks in it before ending any port
        // forward (a new window has none). Only when no window holding a workspace came up
        // does `alert_switch` refuse it with `NO_WINDOW` (#1099).
        super::background::show_window(cx);
        // A recording started on trouble: its notification opens that recording, not an alert.
        // Never silently: what keeps it from opening is said as an alert that can't open is.
        if let Some(id) = response.tag.strip_prefix(RECORDING_TAG_PREFIX) {
            // Straight to the workspace, so no wait for the window to become active.
            let opened = id
                .parse::<i64>()
                .map_err(|_| RECORDING_NOT_NAMED)
                .and_then(|id| open_recording(flint_core::recordings::RecordingId(id), cx));
            if let Err(why) = opened {
                center.update(cx, |center, cx| center.refuse(why.to_owned(), cx));
            }
            return;
        }
        if response.tag != super::background::NOTICE_TAG {
            center.update(cx, |center, cx| center.open(&response.tag, cx));
        }
    });
}

/// Opens recording `id` on the Recordings screen of the first window holding a workspace. Sent to
/// the workspace itself, not as an action: the window may not be active yet, having just been
/// brought up, and focus may be in a dialog such as Settings, where no Recordings action is
/// bound. A dialog left open stays open over it. With no such window, says why.
fn open_recording(
    id: flint_core::recordings::RecordingId,
    cx: &mut App,
) -> Result<(), &'static str> {
    for handle in cx.windows() {
        let opened = handle.update(cx, |_, window, cx| {
            let workspace = super::closing::workspace(window, cx)?;
            workspace.update(cx, |ws, cx| ws.show_recordings(Some(id), window, cx));
            Some(())
        });
        if matches!(opened, Ok(Some(()))) {
            return Ok(());
        }
    }
    Err(RECORDING_NO_WINDOW)
}

/// Why a "Recording started" notification opened nothing: no window could show it.
pub(in crate::ui) const RECORDING_NO_WINDOW: &str = "The recording was not opened: no Flint \
    window was open to show it. It is listed under Recordings.";
/// Why a "Recording started" notification opened nothing: it named no recording.
pub(in crate::ui) const RECORDING_NOT_NAMED: &str = "The recording was not opened: the \
    notification did not name one. It is listed under Recordings.";

/// The inbox entry of `alert`'s cluster: the context while it still holds the identity that raised
/// the alert, checked as Open checks it, else that identity apart.
fn source_of(alert: &RecentAlert, clusters: &[ClusterSummary]) -> inbox::Source {
    let context = &alert.notification.cluster;
    let origin = alert.origin_now(clusters);
    let now = clusters.iter().find(|c| *c.info.name == **context);
    if now.is_some_and(|summary| origin.holds(summary)) {
        inbox::Source::Cluster(Arc::clone(context))
    } else {
        inbox::Source::Changed {
            context: Arc::clone(context),
            origin,
        }
    }
}

/// The prompt for `recent`, or why Investigate is unavailable, with `names` built by the caller.
fn investigation_in(
    recent: &RecentAlert,
    model: &ClustersModel,
    names: &flint_core::display::ClusterNames,
) -> Result<String, String> {
    let context = &*recent.notification.cluster;
    let label = names.exact(context);
    let origin = recent.origin_now(&model.clusters);
    check_origin_for(context, &origin, &model.clusters, &label, true)?;
    match event_prompt(&recent.event) {
        InvestigatePrompt::Ready(prompt) => Ok(prompt),
        InvestigatePrompt::Disabled(reason) => Err(reason.message().to_owned()),
    }
}

/// Says an entry is old news, and how old, in `zone`. The year shows once it is not `now`'s.
fn earlier_run_label(at: Timestamp, now: Timestamp, zone: &jiff::tz::TimeZone) -> String {
    let (at, now) = (at.to_zoned(zone.clone()), now.to_zoned(zone.clone()));
    let format = if at.year() == now.year() {
        "%b %-d, %H:%M"
    } else {
        "%b %-d %Y, %H:%M"
    };
    format!("From an earlier run, {}", at.strftime(format))
}

/// A menu row: the whole title, whose label tells clusters apart, then the shortened body.
fn menu_row(notification: &Notification) -> String {
    format!("{}: {}", notification.title, clean(&notification.body))
}

fn alerts_label(global: bool, exceptions: usize) -> String {
    let (default, other) = if global { ("on", "off") } else { ("off", "on") };
    if exceptions == 0 {
        format!("Alerts: {default}")
    } else {
        format!("Alerts: default {default} · {exceptions} {other}")
    }
}

/// The header's notifications menu: the setting, what it covers, what the OS last answered, and
/// a link to Alerts. `None` in a window without a running center.
pub fn render_button(cx: &App) -> Option<impl IntoElement + use<>> {
    let center = cx.try_global::<Alerts>()?.0.clone();
    let state = center.read(cx);
    let setting = alerts_label(state.global, state.exceptions);
    let label: SharedString = match (state.note, state.tracker.unacknowledged_count()) {
        (Some(note), 0) => note.into(),
        (Some(note), count) => format!("{note} ({count})").into(),
        (None, 0) => setting.into(),
        (None, count) => format!("{setting} ({count})").into(),
    };
    Some(
        Button::new("alerts-menu")
            .xsmall()
            .ghost()
            .label(label)
            .tab_stop(true)
            .tooltip("Desktop notifications for problems on watched clusters")
            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, window, cx| {
                menu_fit::dismiss_when_shrunk(window, cx);
                let state = center.read(cx);
                let pending = pending_threshold::PendingChoices::of(state.model.read(cx));
                let menu = menu_fit::fit_menu(menu, window)
                    .item(
                        PopupMenuItem::new("Desktop notifications")
                            .checked(state.global)
                            .on_click(registry::on_click(ToggleDesktopNotifications)),
                    )
                    .label(COVERAGE)
                    .label(NOT_COVERED);
                let mut menu = pending_threshold::submenu(menu, pending, window, cx);
                let state = center.read(cx);
                let model = state.model.read(cx);
                if let Some(active) = model.active_cluster() {
                    let id = active.info.name.clone();
                    let server = active.info.server.as_deref();
                    let own =
                        ClusterAlertChoice::of(model.settings.cluster_alerts_choice(&id, server));
                    let default = if state.global { "on" } else { "off" };
                    menu = menu.separator().label("This cluster");
                    for (text, choice) in [
                        (
                            format!("Use the default ({default})"),
                            ClusterAlertChoice::Default,
                        ),
                        ("Alerts on".to_owned(), ClusterAlertChoice::On),
                        ("Alerts off".to_owned(), ClusterAlertChoice::Off),
                    ] {
                        menu = menu.item(
                            PopupMenuItem::new(text)
                                .checked(own == choice)
                                .disabled(server.is_none())
                                .on_click(registry::on_click(SetClusterAlerts {
                                    cluster: id.clone(),
                                    choice,
                                })),
                        );
                    }
                }
                if let Some(delivery) = &state.delivery {
                    menu = menu.separator().label(delivery.text());
                }
                menu.separator().item(
                    PopupMenuItem::new("Show Alerts").on_click(registry::on_click(ShowAlerts)),
                )
            }),
    )
}

/// Registers a leaf submenu of the Alerts menu so Left/Right Arrow navigation stays consistent
/// whichever side it opened on.
pub(super) fn register_leaf_submenu(
    menu: &gpui_kit::component::menu::PopupMenu,
    parent: WeakFocusHandle,
    cx: &mut Context<gpui_kit::component::menu::PopupMenu>,
) {
    inbox::register_leaf_submenu(menu, parent, cx);
}

#[path = "alert_inbox.rs"]
pub(super) mod inbox;

#[cfg(test)]
#[path = "alert_center_tests.rs"]
mod tests;
