//! How the inbox follows the problems suppressions hide.
//!
//! An entry stays as it is, with its snooze and acknowledgement, and is only marked suppressed:
//! it is no new alert meanwhile. The mark is saved. Ending the suppression clears it
//! ([`AlertTracker::open_again`]), and expiring does not: that is how the next check knows whether
//! to tell the problem again. A problem that starts while hidden gets an entry too, never sent and
//! not listed, so that it is told once it shows. The rules are in the documentation of
//! `flint_core::alerts::hidden`.

// module-tests: alert_hidden_tests.rs

use std::sync::Arc;

use flint_core::alerts::{AlertEvent, AlertKey, HiddenChange};
use flint_core::problems::Problem;
use flint_core::suppressions::{Suppression, hides};
use jiff::Timestamp;

use super::pass::{Standing, Suppressed, SuppressedEntries};
use super::{AlertOrigin, AlertTracker, Delivery, RecentAlert};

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

    /// Enters what happened to a hidden problem of the cluster of `of`. Nothing is sent.
    pub(super) fn follow_hidden(
        &mut self,
        change: HiddenChange,
        cluster: &Arc<str>,
        of: &Standing,
        now: Timestamp,
    ) {
        let server = of.origin.pin.server.as_deref();
        let quietly = |tracker: &mut Self, event, as_entry: fn(&mut RecentAlert)| {
            tracker.enter(event, &of.origin, &of.label, false, now);
            if let Some(entry) = tracker.recent.back_mut() {
                entry.delivery = Delivery::Suppressed;
                as_entry(entry);
            }
        };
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
                } else {
                    let event = AlertEvent::Raised(alert);
                    quietly(self, event, |entry| entry.suppressed = true);
                }
            }
            HiddenChange::Recovered(key) => {
                let Some(entry) = self.suppressed_entry(cluster, server, &key) else {
                    return;
                };
                let told = entry.delivery != Delivery::Suppressed;
                entry.suppressed = false;
                entry.acknowledged = true;
                entry.snoozed_until = None;
                entry.changed();
                if told && let AlertEvent::Raised(alert) = entry.event.clone() {
                    let event = AlertEvent::Resolved(alert);
                    quietly(self, event, |entry| entry.acknowledged = true);
                }
            }
            HiddenChange::Summarised(key) => {
                if let Some(entry) = self.suppressed_entry(cluster, server, &key) {
                    entry.suppressed = false;
                    entry.changed();
                }
            }
        }
    }

    /// A person ended `rule`: clears the mark of the entries it alone hid, so their problems go on
    /// without being told again. One that was never told keeps its mark, and is told. `others` are
    /// the suppressions still in force, and `hidden` the problems last seen hidden on the cluster.
    /// One that `others` hide after all is marked again by the next check.
    pub(super) fn open_again(
        &mut self,
        rule: &Suppression,
        others: &[Suppression],
        hidden: &[Problem],
        now: Timestamp,
    ) {
        let server = rule.server.as_str();
        for entry in &mut self.recent {
            let AlertEvent::Raised(alert) = &entry.event else {
                continue;
            };
            if !entry.suppressed
                || entry.delivery == Delivery::Suppressed
                || !entry.belongs(&rule.cluster, Some(server))
            {
                continue;
            }
            let key = &alert.key;
            let mut seen = hidden
                .iter()
                .filter(|p| AlertKey::of(p.kind(), &p.id.subject, p.owner.as_ref()) == *key)
                .peekable();
            let alone = if seen.peek().is_some() {
                // One of its problems shows from now on.
                seen.any(|p| rule.matches(server, p, now) && !hides(others, server, p, now))
            } else {
                // Not checked yet, or not since it was hidden: the rules have to say.
                let other = |other: &Suppression| {
                    other.cluster == rule.cluster
                        && other.server == rule.server
                        && other.covers(key) == Some(true)
                };
                rule.covers(key) != Some(false) && !others.iter().any(other)
            };
            if alone {
                entry.suppressed = false;
                entry.changed();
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
