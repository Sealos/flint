//! How the inbox follows the problems suppressions hide.
//!
//! An entry stays as it is, with its snooze and acknowledgement, and is only marked suppressed:
//! it is no new alert until nothing hides its problem. A problem that starts while hidden gets an
//! entry too, never sent and not listed, so that also after a restart it is told once it shows.
//! The rules are in [`flint_core::alerts::HiddenChange`]'s module.

// module-tests: alert_hidden_tests.rs

use std::sync::Arc;

use flint_core::alerts::{AlertEvent, AlertKey, HiddenChange};
use jiff::Timestamp;

use super::pass::{Standing, Suppressed, SuppressedEntries};
use super::{AlertOrigin, AlertTracker, Delivery, RecentAlert};
use crate::notifications::Notification;

impl AlertTracker {
    /// The entries marked suppressed, by cluster.
    pub(super) fn suppressed_entries(&self) -> SuppressedEntries {
        let mut entries = SuppressedEntries::new();
        for recent in self.recent.iter().filter(|r| r.suppressed) {
            if let AlertEvent::Raised(alert) = &recent.event {
                let cluster = Arc::clone(&recent.notification.cluster);
                entries.entry(cluster).or_default().push(Suppressed {
                    server: recent.server().map(str::to_owned),
                    key: alert.key.clone(),
                    told: recent.delivery != Delivery::Suppressed,
                });
            }
        }
        entries
    }

    /// Where the newest entry about `key` is, if that raised it.
    fn open_entry(&self, cluster: &str, server: Option<&str>, key: &AlertKey) -> Option<usize> {
        let at = self.recent.iter().rposition(|r| {
            r.belongs(cluster, server)
                && matches!(&r.event, AlertEvent::Raised(alert) | AlertEvent::Resolved(alert)
                    if alert.key == *key)
        })?;
        matches!(self.recent[at].event, AlertEvent::Raised(_)).then_some(at)
    }

    /// The entry marked suppressed for `key`.
    fn suppressed_entry(
        &mut self,
        cluster: &str,
        server: Option<&str>,
        key: &AlertKey,
    ) -> Option<&mut RecentAlert> {
        let at = self.open_entry(cluster, server, key)?;
        self.recent.get_mut(at).filter(|entry| entry.suppressed)
    }

    /// Enters what happened to a hidden problem of the cluster of `of`. Returns what to send: one
    /// that waited for permission to notify when it was hidden, if nothing hides it already.
    pub(super) fn follow_hidden(
        &mut self,
        change: HiddenChange,
        cluster: &Arc<str>,
        of: &Standing,
        now: Timestamp,
    ) -> Option<Notification> {
        let server = of.origin.pin.server.as_deref();
        match change {
            HiddenChange::Hid { alert, told } => {
                // One not told that an entry of this run is about is a later one.
                let entry = self
                    .open_entry(cluster, server, &alert.key)
                    .map(|at| &mut self.recent[at])
                    .filter(|entry| told || entry.suppressed || entry.earlier_run);
                if let Some(entry) = entry {
                    entry.suppressed = true;
                    if entry.delivery == Delivery::AwaitingPermission {
                        entry.delivery = Delivery::Suppressed;
                    }
                    entry.changed();
                } else if !told {
                    let event = AlertEvent::Raised(alert);
                    self.enter(event, &of.origin, &of.label, false, now);
                    let entry = self.recent.back_mut()?;
                    entry.suppressed = true;
                    entry.delivery = Delivery::Suppressed;
                }
                None
            }
            HiddenChange::Recovered(key) => {
                let entry = self.suppressed_entry(cluster, server, &key)?;
                let told = entry.delivery != Delivery::Suppressed;
                entry.suppressed = false;
                entry.acknowledged = true;
                entry.snoozed_until = None;
                entry.changed();
                let AlertEvent::Raised(alert) = entry.event.clone() else {
                    return None;
                };
                if told {
                    let event = AlertEvent::Resolved(alert);
                    self.enter(event, &of.origin, &of.label, false, now);
                    let entry = self.recent.back_mut()?;
                    entry.delivery = Delivery::Suppressed;
                    entry.acknowledged = true;
                }
                None
            }
            HiddenChange::Returned { key, told } => {
                let entry = self.suppressed_entry(cluster, server, &key)?;
                entry.suppressed = false;
                entry.changed();
                if !told || entry.delivery != Delivery::Suppressed || !of.deliver {
                    return None;
                }
                entry.delivery = Delivery::Sending;
                let (event, notification) = (entry.event.clone(), entry.notification.clone());
                self.outbox.push(event);
                Some(notification)
            }
        }
    }

    /// Lets go of the suppressed entry `event` raises again. Returns it if it was never told: the
    /// new entry stands for the same incident.
    pub(super) fn supersede_suppressed(
        &mut self,
        event: &AlertEvent,
        origin: &AlertOrigin,
    ) -> Option<RecentAlert> {
        let AlertEvent::Raised(alert) = event else {
            return None;
        };
        let server = origin.pin.server.as_deref();
        let at = self.open_entry(&alert.cluster, server, &alert.key)?;
        let entry = self.recent.get_mut(at).filter(|entry| entry.suppressed)?;
        if entry.delivery == Delivery::Suppressed {
            return self.recent.remove(at);
        }
        entry.suppressed = false;
        entry.acknowledged = true;
        entry.changed();
        None
    }
}

#[cfg(test)]
#[path = "alert_hidden_tests.rs"]
mod tests;
