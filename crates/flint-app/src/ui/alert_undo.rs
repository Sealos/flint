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
use jiff::Timestamp;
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
                    .filter(|r| !r.acknowledged && shown.contains(r.notification.tag.as_str()))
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
            if alert.acknowledged || !chosen(alert) {
                continue;
            }
            done.push((alert.id.clone(), alert.snoozed_until.take()));
            alert.acknowledged = true;
            alert.changed();
        }
        Acknowledged(done)
    }

    /// Makes the alerts of `done` new again, and snoozed again where the snooze still runs.
    pub(super) fn undo_acknowledge(&mut self, done: Acknowledged, now: Timestamp) {
        let mut done: HashMap<String, Option<Timestamp>> = done.0.into_iter().collect();
        for alert in &mut self.recent {
            let Some(snoozed_until) = done.remove(&alert.id) else {
                continue;
            };
            if !alert.acknowledged {
                continue;
            }
            alert.acknowledged = false;
            alert.undone_acks = alert.undone_acks.saturating_add(1);
            alert.snoozed_until = snoozed_until.filter(|until| *until > now);
            alert.changed();
        }
    }
}

impl AlertCenter {
    /// Follows up on a bulk acknowledgement: offers to undo it for [`UNDO_TIME`].
    pub(super) fn acknowledged(&mut self, done: Acknowledged, cx: &mut Context<Self>) {
        if done.0.is_empty() {
            return;
        }
        self.undo = Some(done);
        self._undo = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(UNDO_TIME).await;
            let _ = this.update(cx, |this, cx| {
                this.undo = None;
                cx.notify();
            });
        });
        cx.notify();
    }

    pub(super) fn undo_acknowledge(&mut self, cx: &mut Context<Self>) {
        let Some(done) = self.undo.take() else {
            return;
        };
        self._undo = Task::ready(());
        self.tracker.undo_acknowledge(done, Timestamp::now());
        cx.notify();
    }
}

/// The offer to undo the last bulk acknowledgement, while it stands.
pub(in crate::ui) fn render(cx: &App) -> Option<AnyElement> {
    let count = (cx.try_global::<Alerts>()?.0.read(cx).undo.as_ref()?)
        .0
        .len();
    let text = match count {
        1 => "Acknowledged 1 alert.".to_owned(),
        n => format!("Acknowledged {n} alerts."),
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
            .child(
                Button::new("alerts-undo")
                    .xsmall()
                    .tab_stop(true)
                    .label("Undo")
                    .accessibility_label("Undo the acknowledgement")
                    .on_click(registry::on_click(UndoAcknowledgeAlerts)),
            )
            .test_support()
            .into_any_element(),
    )
}

#[cfg(test)]
#[path = "alert_undo_tests.rs"]
mod tests;
