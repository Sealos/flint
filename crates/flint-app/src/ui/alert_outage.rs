//! One outage of a watched cluster is one alert, from the first check it misses to its next full
//! check, whatever keeps it from being checked: it is not in kubeconfig, it needs a sign-in, it
//! can't be reached, it points at another server than the watched one, or some of it can't be read.
//!
//! The open entry of the inbox is the outage. It is saved with the inbox, and every pass hands it
//! to the engine ([`flint_core::alerts::AlertEngine::recall_outage`]), so nothing else has to
//! remember it: not a restart, a context in a new slot, or a pass that was dropped.
//!
//! | State | What happens | Result |
//! |---|---|---|
//! | none | a check is missed | the grace starts; it runs on through a new slot and another reason |
//! | none, in the grace | a full check | nothing was told, nothing is |
//! | none | the grace is over | one alert, with the reason then |
//! | open | another check is missed for the same reason | nothing |
//! | open | the reason changes | the entry's text changes, with the time; nothing is sent |
//! | open | Flint restarts | it stays open: told before, and with the same start |
//! | open | the context is back in a new slot on the same server | it stays open, and opens the cluster as it is now |
//! | open | a full check | it closes, and the recovery is told |
//! | open | the context points at another server | it closes as ended; no recovery is told |
//! | open | its watch is stopped, saved or not, and nothing else reads it | as above |
//! | open | its watch is stopped while it is the open cluster | as any open cluster: it recovers when it is read |
//! | open | its watch is stopped while it is not in kubeconfig | it is dropped with the rest of that cluster |
//! | none, in the grace | nothing is known of its watch: a kubeconfig file or `settings.toml` can't be read, the core has not said yet, or it waits for its turn to connect | nothing is told, and that time does not count: the grace goes on where it was once it is known. A server that shows behind a file that can't be read is no move |
//! | none | a confirmed change of its server or proxy waits for the person to confirm the watch | a check missed, on the new server |
//! | open | the inbox closed it beside a pass that was dropped | it is over; the next check missed starts another |
//! | open | it lasts longer than the history keeps | it stays |
//! | open | the same | nothing: no change and no close, except by a full check |
//! | none | it is watched, and the grace is over while `settings.toml` can't be read | it waits, as that file says whether to notify; told once it reads again, if the outage lasts |
//!
//! Suppressions hide problems and never an outage. What one hides stays hidden through an outage, and
//! one that is over by its end is told by the first check that shows it, as in
//! `flint_core::alerts::hidden`.
//!
//! Open is an entry whose [`IncidentHistory::resolved_at`] is not set and that no later entry
//! about the same cluster's availability follows.
//!
//! [`IncidentHistory::resolved_at`]: flint_core::incident_history::IncidentHistory::resolved_at

// module-tests: alert_outage_tests.rs

use std::collections::HashMap;
use std::sync::Arc;

use flint_core::alerts::{AlertEvent, CoverageLoss, OutageChange};
use flint_core::incident_history::Incident;
use flint_core::settings::server_identity;
use jiff::Timestamp;

use super::pass::{Standing, View};
use super::{AlertOrigin, AlertTracker, RecentAlert};

/// An outage the inbox holds open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct OpenOutage {
    pub(super) server: Option<String>,
    pub(super) since: Timestamp,
    pub(super) reason: CoverageLoss,
}

/// [`OpenOutage`]s by cluster.
pub(super) type OpenOutages = HashMap<Arc<str>, OpenOutage>;

/// Whether both are one API server. A saved watch behind a proxy lost its trailing slash.
fn same_server(a: Option<&str>, b: Option<&str>) -> bool {
    a.map(server_identity) == b.map(server_identity)
}

/// Whether an entry about `event`, raised on `server`, is of the context that shows `now`. Compared
/// exactly, but for an outage: a cluster not in kubeconfig is known by its saved watch alone.
pub(super) fn raised_on(event: &AlertEvent, server: Option<&str>, now: Option<&str>) -> bool {
    if is_availability(event) {
        same_server(server, now)
    } else {
        server == now
    }
}

impl AlertOrigin {
    pub(super) fn same_server(&self, server: Option<&str>) -> bool {
        same_server(self.pin.server.as_deref(), server)
    }
}

/// Whether `event` is about whether its cluster can be checked.
fn is_availability(event: &AlertEvent) -> bool {
    matches!(
        event,
        AlertEvent::ClusterUnavailable { .. } | AlertEvent::ClusterAvailable { .. }
    )
}

impl RecentAlert {
    /// It is an outage that is not over.
    pub(super) fn is_open_outage(&self) -> bool {
        matches!(self.event, AlertEvent::ClusterUnavailable { .. })
            && self.history.resolved_at.is_none()
    }

    /// [`Self::is_open_outage`] of a watched cluster, which the engine goes on from.
    pub(super) fn is_kept_outage(&self) -> bool {
        let watched = |event: &AlertEvent| {
            matches!(
                event,
                AlertEvent::ClusterUnavailable {
                    reason: Some(_),
                    ..
                }
            )
        };
        self.is_open_outage() && watched(&self.event)
    }

    /// When its outage closed, or else when its reason last changed, in words.
    pub(super) fn outage_note(&self, now: Timestamp, zone: &jiff::tz::TimeZone) -> Option<String> {
        if !matches!(self.event, AlertEvent::ClusterUnavailable { .. }) {
            return None;
        }
        let time = |at| super::inbox::short_time(at, now, zone);
        match self.history.resolved_at {
            Some(at) => Some(format!("over since {}", time(at))),
            None if self.history.last_seen > self.at => {
                Some(format!("changed {}", time(self.history.last_seen)))
            }
            None => None,
        }
    }
}

impl AlertTracker {
    /// Where the open outage of `cluster` on `server` is.
    fn open_outage(&self, cluster: &str, server: Option<&str>) -> Option<usize> {
        let at = self.recent.iter().rposition(|r| {
            &*r.notification.cluster == cluster
                && same_server(r.server(), server)
                && is_availability(&r.event)
        })?;
        self.recent[at].is_open_outage().then_some(at)
    }

    /// Ends the outages of clusters that now point at another server, and returns the ones open.
    pub(super) fn begin_outages(&mut self, view: &View, now: Timestamp) -> OpenOutages {
        let mut outages = OpenOutages::new();
        for standing in &view.clusters {
            let cluster = &standing.cluster;
            if !standing.provisional {
                self.end_outages_elsewhere(cluster, &standing.origin, now);
            }
            let server = standing.origin.pin.server.as_deref();
            let open = self.open_outage(cluster, server);
            if let Some(open) = open.map(|at| &mut self.recent[at])
                && open.origin != standing.origin
                && !standing.provisional
            {
                // It opens the cluster as it is now, not the slot it was told for.
                open.origin = standing.origin.clone();
                open.changed();
            }
            if let Some(open) = open.map(|at| &self.recent[at])
                && let AlertEvent::ClusterUnavailable {
                    reason: Some(reason),
                    ..
                } = open.event
            {
                let outage = OpenOutage {
                    server: open.server().map(str::to_owned),
                    since: open.at,
                    reason,
                };
                outages.insert(Arc::clone(cluster), outage);
            }
        }
        outages
    }

    /// `cluster` is `origin` now: an outage it had on another server is over. One of an earlier run
    /// waits, unlisted, for that server.
    fn end_outages_elsewhere(&mut self, cluster: &Arc<str>, origin: &AlertOrigin, now: Timestamp) {
        let elsewhere = |recent: &&mut RecentAlert| {
            recent.notification.cluster == *cluster
                && recent.is_open_outage()
                && !origin.same_server(recent.server())
        };
        for recent in self.recent.iter_mut().filter(elsewhere) {
            recent.end_outage(now);
        }
        let elsewhere = |incident: &&mut Incident| {
            incident.cluster == *cluster
                && matches!(incident.event, AlertEvent::ClusterUnavailable { .. })
                && incident.history.resolved_at.is_none()
                && !origin.same_server(Some(&incident.server))
        };
        for incident in self.waiting.iter_mut().filter(elsewhere) {
            incident.history.resolved_at = Some(now);
            incident.acknowledged = true;
            incident.snoozed_until = None;
            incident.revision = incident.revision.saturating_add(1);
        }
    }

    /// Enters what happened to the outage told of the cluster of `of`. Nothing is sent.
    pub(super) fn follow_outage(
        &mut self,
        change: OutageChange,
        cluster: &Arc<str>,
        of: &Standing,
        now: Timestamp,
    ) {
        let server = of.origin.pin.server.as_deref();
        let Some(at) = self.open_outage(cluster, server) else {
            return;
        };
        let entry = &mut self.recent[at];
        match change {
            OutageChange::Ended => entry.end_outage(now),
            OutageChange::Reason(new) => {
                if let AlertEvent::ClusterUnavailable { reason, .. } = &mut entry.event {
                    *reason = Some(new);
                }
                entry.notification.body = entry.event.text();
                entry.history.last_seen = now;
                entry.changed();
            }
        }
    }

    /// `event`, about to be entered for `origin`, may end the open outage as recovered.
    pub(super) fn close_recovered(
        &mut self,
        event: &AlertEvent,
        origin: &AlertOrigin,
        now: Timestamp,
    ) {
        if let AlertEvent::ClusterAvailable { cluster } = event
            && let Some(at) = self.open_outage(cluster, origin.pin.server.as_deref())
        {
            let entry = &mut self.recent[at];
            entry.history.resolved_at = Some(now);
            entry.changed();
        }
    }
}

impl RecentAlert {
    /// Closes it without a recovery: there is nothing left to do about it.
    fn end_outage(&mut self, now: Timestamp) {
        self.history.resolved_at = Some(now);
        self.acknowledged = true;
        self.snoozed_until = None;
        self.changed();
    }
}

#[cfg(test)]
#[path = "alert_outage_tests.rs"]
mod tests;
