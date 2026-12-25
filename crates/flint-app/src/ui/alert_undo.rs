//! Acknowledging several alerts at once, and taking it back for a few seconds (#1400).
//!
//! A bulk acknowledgement acts on the alerts that were on screen when it was drawn, as they were
//! then, so one that arrived or changed since stays new. Undo gives back exactly those it
//! acknowledged, with the snoozes it ended.

// module-tests: alert_undo_tests.rs

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::Button;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex};
use gpui_kit::*;
use jiff::{SignedDuration, Timestamp};
use serde::Deserialize;

use super::{AcknowledgeAllAlerts, AlertCenter, AlertTracker, Alerts, RecentAlert};
use crate::ui::registry;

/// How long Undo is offered.
pub(super) const UNDO_TIME: Duration = Duration::from_secs(10);

/// Take back the last acknowledgement of several alerts.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct UndoAcknowledgeAlerts;

/// What one bulk acknowledgement changed: each alert's ID and the snooze it ended.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Acknowledged(Vec<(String, Option<Timestamp>)>);

/// What is said of the last bulk acknowledgement.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum Offer {
    #[default]
    None,
    /// It can be undone.
    Undo(Acknowledged),
    /// It was undone, and this many of all alerts did not come back.
    Missing { missing: usize, all: usize },
}

/// A time to note a change to an acknowledgement at, after `last`: the later of two changes counts,
/// and a clock set back must not make this one the earlier.
pub(super) fn later(last: Option<Timestamp>) -> Timestamp {
    let now = Timestamp::now();
    last.map_or(now, |last| now.max(last + SignedDuration::from_millis(1)))
}

impl AlertTracker {
    /// Acknowledges the alerts of `shown` as they are now.
    pub(super) fn bulk_action<'a>(
        &self,
        shown: impl IntoIterator<Item = &'a str>,
    ) -> AcknowledgeAllAlerts {
        let shown: HashSet<&str> = shown.into_iter().collect();
        AcknowledgeAllAlerts {
            snapshot: Some(
                self.recent
                    .iter()
                    .filter(|r| !r.acknowledged && !r.suppressed)
                    .filter(|r| shown.contains(r.notification.tag.as_str()))
                    .map(|r| (r.id.clone(), r.revision))
                    .collect(),
            ),
        }
    }

    pub(super) fn acknowledge_all(&mut self, action: &AcknowledgeAllAlerts) -> Acknowledged {
        self.acknowledge_where(|alert| {
            (action.snapshot.as_ref())
                .is_none_or(|snapshot| snapshot.get(&alert.id) == Some(&alert.revision))
        })
    }

    pub(super) fn acknowledge_tags(&mut self, tags: &[String]) -> Acknowledged {
        let tags: HashSet<&str> = tags.iter().map(String::as_str).collect();
        self.acknowledge_where(|alert| tags.contains(alert.notification.tag.as_str()))
    }

    fn acknowledge_where(&mut self, chosen: impl Fn(&RecentAlert) -> bool) -> Acknowledged {
        let mut done = Vec::new();
        for alert in &mut self.recent {
            if alert.acknowledged || alert.suppressed || !chosen(alert) {
                continue;
            }
            let snoozed_until = alert.set_acknowledged(true);
            done.push((alert.id.clone(), snoozed_until));
        }
        // One that changes nothing leaves the offer before it as it is.
        if !done.is_empty() {
            self.undoable = done.iter().map(|(id, _)| id.clone()).collect();
        }
        Acknowledged(done)
    }

    /// Makes the alerts of `done` new again, and snoozed again where the snooze still runs, those
    /// that wait for their context's server included. Returns how many are not there any more.
    pub(super) fn undo_acknowledge(&mut self, done: Acknowledged, now: Timestamp) -> usize {
        self.undoable.clear();
        let mut done: HashMap<String, Option<Timestamp>> = done.0.into_iter().collect();
        let running = |until: Option<Timestamp>| until.filter(|until| *until > now);
        for alert in &mut self.recent {
            if let Some(snoozed_until) = done.remove(&alert.id)
                && alert.acknowledged
            {
                alert.set_acknowledged(false);
                alert.snoozed_until = running(snoozed_until);
            }
        }
        for incident in &mut self.waiting {
            if let Some(snoozed_until) = done.remove(&incident.id)
                && incident.acknowledged
            {
                incident.acknowledged = false;
                incident.ack_changed = Some(later(incident.ack_changed));
                incident.snoozed_until = running(snoozed_until);
                incident.revision = incident.revision.saturating_add(1);
            }
        }
        done.len()
    }
}

impl AlertCenter {
    /// Follows up on a bulk acknowledgement: offers to undo it for [`UNDO_TIME`].
    pub(super) fn acknowledged(&mut self, done: Acknowledged, cx: &mut Context<Self>) {
        if done.0.is_empty() {
            return;
        }
        self.offer(Offer::Undo(done), cx);
    }

    /// Shows `offer` for [`UNDO_TIME`].
    fn offer(&mut self, offer: Offer, cx: &mut Context<Self>) {
        self.undo = offer;
        self._undo = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(UNDO_TIME).await;
            let _ = this.update(cx, |this, cx| {
                this.undo = Offer::None;
                this.tracker.undoable.clear();
                cx.notify();
            });
        });
        cx.notify();
    }

    pub(super) fn undo_acknowledge(&mut self, cx: &mut Context<Self>) {
        let Offer::Undo(done) = std::mem::take(&mut self.undo) else {
            return;
        };
        self._undo = Task::ready(());
        let all = done.0.len();
        let missing = self.tracker.undo_acknowledge(done, Timestamp::now());
        if missing > 0 {
            self.offer(Offer::Missing { missing, all }, cx);
        }
        cx.notify();
    }
}

/// Whether the last bulk acknowledgement can still be undone: until then its alerts are not over
/// and done with.
pub(in crate::ui) fn offered(cx: &App) -> bool {
    cx.try_global::<Alerts>()
        .is_some_and(|alerts| matches!(alerts.0.read(cx).undo, Offer::Undo(_)))
}

/// The offer to undo the last bulk acknowledgement, or what an undo could not bring back.
pub(in crate::ui) fn render(cx: &App) -> Option<AnyElement> {
    let (text, undo) = match &cx.try_global::<Alerts>()?.0.read(cx).undo {
        Offer::None => return None,
        Offer::Undo(done) if done.0.len() == 1 => ("Acknowledged 1 alert.".to_owned(), true),
        Offer::Undo(done) => (format!("Acknowledged {} alerts.", done.0.len()), true),
        Offer::Missing { missing, all } => (
            format!(
                "{} of {all} alerts are new again. {missing} left the list meanwhile.",
                all - missing
            ),
            false,
        ),
    };
    Some(
        h_flex()
            .id("alerts-undo-offer")
            .aria_label(text.clone())
            .flex_none()
            .gap_2()
            .text_xs()
            .text_color(cx.theme().muted_foreground)
            .child(text)
            .children(undo.then(|| {
                Button::new("alerts-undo")
                    .xsmall()
                    .tab_stop(true)
                    .label("Undo")
                    .accessibility_label("Undo the acknowledgement")
                    .on_click(registry::on_click(UndoAcknowledgeAlerts))
            }))
            .test_support()
            .into_any_element(),
    )
}

#[cfg(test)]
#[path = "alert_undo_tests.rs"]
mod tests;
