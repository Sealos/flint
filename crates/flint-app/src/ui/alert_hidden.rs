//! How the inbox follows the problems suppressions hide.
//!
//! An entry stays as it is, with its snooze and acknowledgement, and is only marked suppressed:
//! it is no new alert meanwhile. The mark is saved. A person who ends the suppression clears it where
//! Flint sees that nothing else hid the problem ([`AlertTracker::hidden_by_alone`]). Where it stays,
//! the next check tells the problem again. A problem that starts while hidden gets an entry too, never sent and
//! not listed, so that it is told once it shows. The rules are in the documentation of
//! `flint_core::alerts::hidden`.

// module-tests: alert_hidden_tests.rs

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use flint_core::alerts::{AlertEvent, AlertKey, HiddenChange};
use flint_core::incident_history::DEFAULT_MAX_AGE;
use flint_core::problems::Problem;
use flint_core::suppressions::{Suppression, hides};
use jiff::Timestamp;

use super::pass::{Listed, ListedEntries, Standing};
use super::{AlertOrigin, AlertTracker, Delivery, RecentAlert};

impl AlertTracker {
    /// The entries whose problem goes on as far as the inbox knows, by cluster: those marked
    /// suppressed, and the newest of each other alert if it is a raise that is not over.
    pub(super) fn listed_entries(&self) -> ListedEntries {
        let mut entries = ListedEntries::new();
        let mut seen = HashSet::new();
        let marked = self.recent.iter().filter(|r| r.suppressed);
        let newest = self.recent.iter().rev().filter(|r| !r.suppressed);
        for recent in marked.chain(newest) {
            let Some(key) = recent.key() else {
                continue;
            };
            let first = seen.insert((&recent.notification.cluster, recent.server(), key));
            let going_on = matches!(recent.event, AlertEvent::Raised(_))
                && recent.recovered_at().is_none()
                && !recent.never_told();
            if recent.suppressed || (first && going_on) {
                let cluster = Arc::clone(&recent.notification.cluster);
                entries.entry(cluster).or_default().push(Listed {
                    server: recent.server().map(str::to_owned),
                    key: key.clone(),
                    // The recovery of one from before recoveries were noted may have been told.
                    told: recent.delivery != Delivery::Suppressed
                        && !recent.in_summary
                        && (recent.suppressed || recent.notes_recovery),
                    hidden: recent.suppressed,
                });
            }
        }
        entries
    }

    /// Where the entry about `key` is that is still open: the one marked suppressed, else the newest
    /// if that raised it. Entries of one instant can be listed in any order after a restart, so a
    /// marked one counts wherever it is.
    fn open_entry(&self, cluster: &str, server: Option<&str>, key: &AlertKey) -> Option<usize> {
        let about = |r: &RecentAlert| {
            r.belongs(cluster, server)
                && matches!(&r.event, AlertEvent::Raised(alert) | AlertEvent::Resolved(alert)
                    if alert.key == *key)
        };
        let raised = |r: &RecentAlert| matches!(r.event, AlertEvent::Raised(_));
        let marked = |r: &RecentAlert| r.suppressed && raised(r) && about(r);
        self.recent.iter().rposition(marked).or_else(|| {
            let newest = self.recent.iter().rposition(about)?;
            raised(&self.recent[newest]).then_some(newest)
        })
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
            let tag = tracker.enter(event, &of.origin, &of.label, false, now).tag;
            // A full inbox may not have kept it.
            let mut entries = tracker.recent.iter_mut().rev();
            if let Some(entry) = entries.find(|r| r.notification.tag == tag) {
                entry.delivery = Delivery::Suppressed;
                as_entry(entry);
            }
        };
        match change {
            HiddenChange::Hid { alert, told } => {
                let entry = self
                    .open_entry(cluster, server, &alert.key)
                    .map(|at| &mut self.recent[at]);
                // Only one the engine raised, or was handed, is known to be about this incident.
                // Another gets an entry of its own, which says it was not told.
                if let Some(entry) = entry
                    && (told || entry.suppressed)
                {
                    entry.suppressed = true;
                    if entry.delivery == Delivery::AwaitingPermission {
                        entry.delivery = Delivery::Suppressed;
                    }
                    entry.changed();
                } else {
                    // It is not told, so it takes no other's place: it is told once it shows.
                    if !self.has_room() {
                        return;
                    }
                    // An older one no longer needs anyone: the new one stands for what goes on.
                    if let Some(at) = self.open_entry(cluster, server, &alert.key) {
                        self.recent[at].set_acknowledged(true);
                    }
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
                entry.set_acknowledged(true);
                if told && let AlertEvent::Raised(alert) = entry.event.clone() {
                    let event = AlertEvent::Resolved(alert);
                    quietly(self, event, |entry| entry.acknowledged = true);
                }
            }
            HiddenChange::Summarised(key) => {
                let Some(entry) = self.suppressed_entry(cluster, server, &key) else {
                    return;
                };
                // Entered as any alert that is due, only not sent on its own.
                let event = entry.event.clone();
                self.enter_summarised(event, of, now);
            }
        }
    }

    /// The entries whose alert `rule` alone hides, by tag, as `seen` shows it: the current problems
    /// of its cluster, shown or hidden, or `None` where they cannot be read. `others` are the other
    /// suppressions in force. In doubt an entry is left out, so its problem is told again.
    pub(super) fn hidden_by_alone(
        &self,
        rule: &Suppression,
        others: &[Suppression],
        seen: Option<&[Problem]>,
        now: Timestamp,
    ) -> Vec<String> {
        let server = rule.server.as_str();
        // Whether the rule alone hides a problem of it, and whether nothing hides one.
        let mut alerts: HashMap<AlertKey, (bool, bool)> = HashMap::new();
        for problem in seen.into_iter().flatten() {
            let by_rule = rule.matches(server, problem, now);
            let by_others = hides(others, server, problem, now);
            let key = AlertKey::of(
                problem.kind(),
                &problem.id.subject,
                problem.owner.as_ref().filter(|_| problem.owner_known),
            );
            let (alone, shows) = alerts.entry(key).or_default();
            *alone |= by_rule && !by_others;
            *shows |= !by_rule && !by_others;
        }
        let alone = |key: &AlertKey| alerts.get(key) == Some(&(true, false));
        self.recent
            .iter()
            .filter(|entry| {
                entry.belongs(&rule.cluster, Some(server))
                    && matches!(&entry.event, AlertEvent::Raised(alert) if alone(&alert.key))
            })
            .map(|entry| entry.notification.tag.clone())
            .collect()
    }

    /// A person ended the suppression that alone hid the entries `tags`: their problems go on
    /// without being told again. Returns the alerts opened, for
    /// [`AlertJudge::open_again`](super::AlertJudge::open_again). The others keep their mark and are
    /// told: one that was never told, one not `followed` by the engine yet, whose recovery could not
    /// be told, and one past the age limit, which the inbox would drop with its mark.
    pub(super) fn open_again(
        &mut self,
        tags: &[String],
        followed: impl Fn(&AlertKey) -> bool,
        now: Timestamp,
    ) -> Vec<AlertKey> {
        let mut opened = Vec::new();
        for entry in &mut self.recent {
            if let AlertEvent::Raised(alert) = &entry.event
                && entry.suppressed
                && entry.delivery != Delivery::Suppressed
                && tags.contains(&entry.notification.tag)
                && now.duration_since(entry.at) <= DEFAULT_MAX_AGE
                && followed(&alert.key)
            {
                opened.push(alert.key.clone());
                entry.suppressed = false;
                entry.changed();
            }
        }
        opened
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
        // An acknowledgement is never taken back, so an acknowledged one gives way to a new entry.
        if entry.delivery == Delivery::Suppressed && !entry.acknowledged {
            return self.recent.remove(at);
        }
        entry.suppressed = false;
        entry.set_acknowledged(true);
        None
    }
}

#[cfg(test)]
#[path = "alert_hidden_tests.rs"]
mod tests;
