//! The inbox at the bottom of the header's Alerts menu: one submenu per cluster, named with what
//! is new on it, then its alerts by severity, each a submenu of labelled actions.
//!
//! - **Short.** The menu itself lists one entry per cluster, never one per alert. A summary of
//!   several clusters, and a context's alerts from an identity it no longer has (as Open checks
//!   it), get entries of their own, so they count against no cluster as it is now. Entries are
//!   cut to leave room for their arrow; an alert's submenu starts with its whole text.
//! - **Readable.** An action names only what it does ("Open", "Snooze 1 h"): the alert it acts
//!   on names the submenu it is in, which is what a screen reader announces on entering it.
//! - **Nothing hidden.** A cluster's submenu shows its newest open alerts. When it holds more, or
//!   acknowledged ones, "All N alerts" lists every one.

use std::rc::Rc;
use std::sync::Arc;

use flint_core::alerts::AlertEvent;
use flint_core::display::middle_truncate;
use flint_core::problems::ProblemSeverity;
use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::*;
use jiff::Timestamp;

use super::{
    AcknowledgeAlert, AlertOrigin, InvestigateAlert, OpenAlert, RecentAlert, SNOOZE_HOURS,
    SnoozeAlert, UnsnoozeAlert, earlier_run_label, menu_row,
};
use crate::ui::{menu_fit, registry};

/// The least of a cluster's name its entry shows.
const MIN_NAME_CHARS: usize = 8;

/// How many open alerts a cluster's submenu shows before "All N alerts".
pub(super) const SHOWN_OPEN: usize = 8;

/// How urgent an inbox entry is, most urgent first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Level {
    Critical,
    Warning,
    /// Recoveries, and summaries of recoveries alone: nothing to act on.
    Other,
}

impl Level {
    pub(super) fn of(event: &AlertEvent) -> Self {
        let severity = |severity| match severity {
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
            | AlertEvent::ClusterAvailable { .. } => Self::Other,
        }
    }

    /// Whether an entry of this level needs someone to look at it.
    pub(super) fn needs_attention(self) -> bool {
        self != Self::Other
    }

    fn heading(self) -> &'static str {
        match self {
            Self::Critical => "Critical",
            Self::Warning => "Warning",
            Self::Other => "Resolved and other",
        }
    }
}

/// One alert as the inbox shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Row {
    pub tag: String,
    /// Its title and shortened body.
    pub text: String,
    pub level: Level,
    pub acknowledged: bool,
    pub snoozed: bool,
    /// When it was raised, as the submenu says.
    pub when: String,
    /// Why no notification was shown for it, when none was.
    pub unsent: Option<String>,
    /// Whether Investigate can copy a prompt, or why not.
    pub investigate: Result<(), String>,
}

impl Row {
    pub(super) fn of(
        alert: &RecentAlert,
        investigate: Result<(), String>,
        now: Timestamp,
        zone: &jiff::tz::TimeZone,
    ) -> Self {
        Self {
            tag: alert.notification.tag.clone(),
            text: menu_row(&alert.notification),
            level: Level::of(&alert.event),
            acknowledged: alert.acknowledged,
            snoozed: alert.snoozed_until.is_some(),
            when: if alert.earlier_run {
                earlier_run_label(alert.at, now, zone)
            } else {
                raised_label(alert.at, now, zone)
            },
            unsent: (alert.delivery == super::Delivery::Off).then(|| alert.delivery.text()),
            investigate,
        }
    }

    /// Open: not acknowledged, snoozed or not.
    fn open(&self) -> bool {
        !self.acknowledged
    }

    /// Counted as new: open, not snoozed, and something to act on.
    fn is_new(&self) -> bool {
        self.open() && !self.snoozed && self.level.needs_attention()
    }

    /// The submenu's name: its state, then the alert.
    pub(super) fn label(&self) -> String {
        if self.acknowledged {
            format!("Acknowledged: {}", self.text)
        } else if self.snoozed {
            format!("Snoozed: {}", self.text)
        } else {
            self.text.clone()
        }
    }
}

/// When an alert of this run was raised: the time today, the day too before today.
pub(super) fn raised_label(at: Timestamp, now: Timestamp, zone: &jiff::tz::TimeZone) -> String {
    let (at, now) = (at.to_zoned(zone.clone()), now.to_zoned(zone.clone()));
    let format = if at.date() == now.date() {
        "%H:%M"
    } else if at.year() == now.year() {
        "%b %-d, %H:%M"
    } else {
        "%b %-d %Y, %H:%M"
    };
    format!("Raised {}", at.strftime(format))
}

/// One cluster's alerts, newest first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Group {
    /// What the cluster is called on screen.
    pub label: String,
    pub rows: Vec<Row>,
}

impl Group {
    fn count(&self, level: Level) -> usize {
        self.rows
            .iter()
            .filter(|r| r.is_new() && r.level == level)
            .count()
    }

    /// The most urgent level with something new, for the order of clusters.
    fn urgency(&self) -> Level {
        (self.rows.iter().filter(|r| r.is_new()))
            .map(|r| r.level)
            .min()
            .unwrap_or(Level::Other)
    }

    /// The cluster's entry: its name, what is new, and how many alerts it holds in all, in at
    /// most `most` characters. Only the name is shortened, in its middle: its end tells apart the
    /// entries of one context.
    pub(super) fn title(&self, most: usize) -> String {
        let counts: Vec<String> = [(Level::Critical, "critical"), (Level::Warning, "warning")]
            .into_iter()
            .filter_map(|(level, word)| {
                let n = self.count(level);
                (n > 0).then(|| format!("{n} {word}"))
            })
            .collect();
        let new = if counts.is_empty() {
            "nothing new".to_owned()
        } else {
            counts.join(", ")
        };
        let all = self.rows.len();
        let all = if all == 1 {
            "1 alert".to_owned()
        } else {
            format!("{all} alerts")
        };
        let rest = format!(": {new} ({all})");
        let room = most
            .saturating_sub(rest.chars().count())
            .max(MIN_NAME_CHARS);
        format!("{}{rest}", middle_truncate(&self.label, room))
    }

    /// What its submenu lists first: the newest open alerts, at most [`SHOWN_OPEN`].
    pub(super) fn shown(&self) -> Vec<&Row> {
        self.rows
            .iter()
            .filter(|r| r.open())
            .take(SHOWN_OPEN)
            .collect()
    }

    /// Whether "All N alerts" lists anything the submenu leaves out.
    pub(super) fn has_more(&self) -> bool {
        self.shown().len() < self.rows.len()
    }
}

/// Where an alert came from, which decides the entry it is listed under.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Source {
    /// A context whose identity is still the one that raised the alert, as Open checks it
    /// ([`AlertOrigin::holds`]).
    Cluster(Arc<str>),
    /// A context changed since: another definition or server, or another slot. Its alerts are
    /// listed apart, one entry per identity they were raised on, and Open refuses them.
    Changed {
        context: Arc<str>,
        origin: AlertOrigin,
    },
    /// A summary of several clusters: counted once, under none of them.
    Fleet,
}

/// The entry for alerts of several clusters.
pub(super) const FLEET_LABEL: &str = "Several clusters";

/// Groups `alerts`, newest first, by [`Source`]: the entries with the most urgent new alerts
/// first, then the one with the newest alert. `label` names an entry, once per entry.
pub(super) fn group(
    alerts: impl IntoIterator<Item = (Source, Row)>,
    label: impl Fn(&Source) -> String,
) -> Vec<Group> {
    let mut groups: Vec<(Source, Group)> = Vec::new();
    for (source, row) in alerts {
        match groups.iter_mut().find(|(s, _)| *s == source) {
            Some((_, group)) => group.rows.push(row),
            None => {
                let label = label(&source);
                groups.push((
                    source,
                    Group {
                        label,
                        rows: vec![row],
                    },
                ));
            }
        }
    }
    // A context changed more than once has one entry per identity: number them, newest first.
    let changed: Vec<Option<Arc<str>>> = (groups.iter())
        .map(|(source, _)| match source {
            Source::Changed { context, .. } => Some(Arc::clone(context)),
            _ => None,
        })
        .collect();
    for (ix, (_, group)) in groups.iter_mut().enumerate() {
        let Some(context) = &changed[ix] else {
            continue;
        };
        let same = |c: &Option<Arc<str>>| c.as_ref() == Some(context);
        if changed.iter().filter(|c| same(c)).count() > 1 {
            let n = changed[..=ix].iter().filter(|c| same(c)).count();
            group.label = format!("{} #{n}", group.label);
        }
    }
    let mut groups: Vec<Group> = groups.into_iter().map(|(_, g)| g).collect();
    // Stable: clusters of the same urgency keep the order of their newest alert.
    groups.sort_by_key(Group::urgency);
    groups
}

/// The inbox's header: how many alerts are new, of how many.
pub(super) fn heading(new: usize, all: usize) -> String {
    format!("Alerts: {new} new of {all}")
}

/// Adds a submenu per cluster in `groups` to `menu`. Every submenu stays inside the window, as
/// the menu does, and scrolls when it is taller.
pub(super) fn add_groups(
    mut menu: PopupMenu,
    groups: Vec<Group>,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let most = menu_fit::submenu_chars(window);
    for group in groups {
        let group = Rc::new(group);
        menu = menu.submenu(group.title(most), window, cx, move |sub, window, cx| {
            cluster_menu(menu_fit::fit_menu(sub, window), &group, window, cx)
        });
    }
    menu
}

/// A cluster's submenu: its newest open alerts by level, then every alert when there are more.
fn cluster_menu(
    mut menu: PopupMenu,
    group: &Rc<Group>,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let shown = group.shown();
    if shown.is_empty() {
        menu = menu.label("Nothing open");
    }
    menu = add_by_level(menu, shown.into_iter(), window, cx);
    if group.has_more() {
        let all = Rc::clone(group);
        menu = menu.separator().submenu(
            format!("All {} alerts", group.rows.len()),
            window,
            cx,
            move |sub, window, cx| {
                add_by_level(menu_fit::fit_menu(sub, window), all.rows.iter(), window, cx)
            },
        );
    }
    menu
}

/// Adds `rows`, under a heading per level, most urgent first and newest first within a level.
fn add_by_level<'a>(
    mut menu: PopupMenu,
    rows: impl Iterator<Item = &'a Row>,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let mut rows: Vec<&Row> = rows.collect();
    rows.sort_by_key(|r| r.level);
    let mut level = None;
    for row in rows {
        if level != Some(row.level) {
            level = Some(row.level);
            menu = menu.label(row.level.heading());
        }
        let row = row.clone();
        let label = menu_fit::shorten(&row.label(), menu_fit::submenu_chars(window));
        menu = menu.submenu(label, window, cx, move |sub, window, _| {
            alert_menu(menu_fit::fit_menu(sub, window), &row)
        });
    }
    menu
}

/// What can be done with one alert, each entry saying only what it does.
pub(super) fn alert_menu(mut menu: PopupMenu, row: &Row) -> PopupMenu {
    let tag = row.tag.clone();
    // The whole alert, which its entry may show cut short, then when it was raised.
    let text = SharedString::from(row.text.clone());
    menu = menu
        .item(
            PopupMenuItem::element(move |window, _| {
                menu_fit::wrapped_label(text.clone()).max_w(menu_fit::note_width(window))
            })
            .disabled(true),
        )
        .label(row.when.clone());
    if let Some(unsent) = &row.unsent {
        menu = menu.label(unsent.clone());
    }
    menu = menu.item(
        PopupMenuItem::new("Open").on_click(registry::on_click(OpenAlert { tag: tag.clone() })),
    );
    if !row.acknowledged {
        menu = menu.item(
            PopupMenuItem::new("Acknowledge")
                .on_click(registry::on_click(AcknowledgeAlert { tag: tag.clone() })),
        );
        if row.snoozed {
            menu = menu.item(
                PopupMenuItem::new("Unsnooze")
                    .on_click(registry::on_click(UnsnoozeAlert { tag: tag.clone() })),
            );
        } else {
            for hours in SNOOZE_HOURS {
                menu = menu.item(PopupMenuItem::new(format!("Snooze {hours} h")).on_click(
                    registry::on_click(SnoozeAlert {
                        tag: tag.clone(),
                        hours,
                    }),
                ));
            }
        }
    }
    menu.item(match &row.investigate {
        Ok(()) => PopupMenuItem::new("Investigate with agent (copies a prompt)")
            .on_click(registry::on_click(InvestigateAlert { tag })),
        Err(why) => PopupMenuItem::new(format!("Investigate unavailable: {why}")).disabled(true),
    })
}

#[cfg(test)]
#[path = "alert_inbox_tests.rs"]
mod tests;
