//! Sidebar Alerts view, grouped by the identity that raised each incident.

use crate::ui::workspace::Workspace;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::DropdownMenu as _;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use flint_core::alerts::AlertEvent;
use flint_core::display::middle_truncate;
use flint_core::handle::ClusterSummary;
use flint_core::incident_history;
use flint_core::problems::ProblemSeverity;
use gpui_kit::base::actions::{SelectLeft, SelectRight};
use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use jiff::Timestamp;
use serde::Deserialize;

use super::menu::Choices;
use super::{
    AcknowledgeAlert, AlertOrigin, InvestigateAlert, OpenAlert, RecentAlert, SNOOZE_HOURS,
    SnoozeAlert, UnsnoozeAlert, earlier_run_label, menu_row,
};
use crate::ui::alert_reach::Reach;
use crate::ui::notice::notice;
use crate::ui::since_last_looked::FLEET_KEY;
use crate::ui::{alert_webhook, menu_fit, registry};

#[path = "alert_suppressions.rs"]
pub(in crate::ui) mod suppressions;

/// The least of a cluster's name its entry shows.
const MIN_NAME_CHARS: usize = 8;

/// How urgent an inbox entry is, most urgent first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Level {
    Critical,
    Warning,
    /// Recoveries, and summaries of recoveries alone: nothing to act on.
    Other,
}

impl From<ProblemSeverity> for Level {
    fn from(severity: ProblemSeverity) -> Self {
        match severity {
            ProblemSeverity::Critical => Self::Critical,
            ProblemSeverity::Warning => Self::Warning,
        }
    }
}

impl Level {
    pub(super) fn of(event: &AlertEvent) -> Self {
        match event {
            AlertEvent::Raised(alert) => alert.severity().into(),
            AlertEvent::ClusterUnavailable { .. } => Self::Warning,
            AlertEvent::Summary(s) if s.new > 0 || s.untracked > 0 => {
                s.highest.map_or(Self::Warning, Self::from)
            }
            AlertEvent::FleetSummary(s) if s.new > 0 || s.untracked > 0 => {
                s.highest.map_or(Self::Warning, Self::from)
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
    pub sets: Vec<String>,
    namespace: Option<String>,
    workload: Option<String>,
    /// The recording linked to the incident in its history, opened at the incident's time.
    recording: Option<registry::OpenRecording>,
    problem: Option<&'static str>,
    age_seconds: i64,
    age: String,
    /// Its title and shortened body.
    pub text: String,
    pub level: Level,
    pub acknowledged: bool,
    /// A suppression hides its problem.
    pub suppressed: bool,
    pub snoozed: bool,
    /// When the problem it raised was found clear again, if it was.
    pub recovered: Option<String>,
    /// The problem or outage it raised is over.
    pub over: bool,
    /// When it was raised.
    pub when: String,
    /// Why no notification was shown for it, when none was.
    pub unsent: Option<String>,
    /// The recording its menu replays, when one is still in the local store.
    pub replay: Option<registry::OpenRecording>,
    /// Prompt restrictions independent of the live cluster check.
    pub investigate: Result<(), String>,
}

/// Use the click-time check, but describe the current state in the menu.
fn open_on(
    goal: &super::AlertGoal,
    context: &str,
    origin: &AlertOrigin,
    clusters: &[ClusterSummary],
) -> Result<(), String> {
    if *goal == super::AlertGoal::Fleet {
        return Ok(());
    }
    super::check_origin(context, origin, clusters, context)
        .map(drop)
        .map_err(|_| {
            match clusters.iter().find(|c| c.info.name == context) {
                None => "cluster is no longer in kubeconfig",
                Some(c) if !origin.holds(c) => "cluster changed since this alert was raised",
                Some(_) => "cluster is paused until its kubeconfig is confirmed",
            }
            .to_owned()
        })
}

impl Row {
    /// Recheck on model changes, since the inbox can outlive a kubeconfig change.
    fn can_open(&self, cx: &App) -> Result<(), String> {
        let (center, alert) = cx
            .try_global::<super::Alerts>()
            .and_then(|alerts| {
                let center = alerts.0.read(cx);
                Some((center, center.tracker.find(&self.tag)?))
            })
            .ok_or_else(|| "alert is no longer available".to_owned())?;
        let clusters = &center.model.read(cx).clusters;
        open_on(
            &super::AlertGoal::of(&alert.event),
            &alert.notification.cluster,
            &alert.origin_now(clusters),
            clusters,
        )
    }

    pub(super) fn of(
        alert: &RecentAlert,
        investigate: Result<(), String>,
        now: Timestamp,
        zone: &jiff::tz::TimeZone,
    ) -> Self {
        Self {
            tag: alert.notification.tag.clone(),
            sets: Vec::new(),
            namespace: match super::AlertGoal::of(&alert.event) {
                super::AlertGoal::Object(object) => object.namespace,
                _ => None,
            },
            recording: alert.recording.map(|id| registry::OpenRecording {
                id: id.0,
                at_ms: Some(alert.at.as_millisecond()),
            }),
            workload: incident_history::workload(&alert.event).map(str::to_owned),
            problem: match &alert.event {
                AlertEvent::Raised(a) | AlertEvent::Resolved(a) => Some(a.key.kind.summary()),
                _ => None,
            },
            age_seconds: now.duration_since(alert.at).as_secs(),
            age: age(now.duration_since(alert.at).as_secs()),
            text: if alert.history.recurrence_count > 0 {
                format!(
                    "{} · Recurrences: {}",
                    menu_row(&alert.notification),
                    alert.history.recurrence_count
                )
            } else {
                menu_row(&alert.notification)
            },
            level: Level::of(&alert.event),
            acknowledged: alert.acknowledged,
            suppressed: alert.suppressed,
            snoozed: alert.snoozed_until.is_some(),
            // An outage says so beside when it was raised.
            recovered: (alert.recovered_at())
                .filter(|_| matches!(alert.event, AlertEvent::Raised(_)))
                .map(|at| format!("Recovered at {}", short_time(at, now, zone))),
            over: alert.recovered_at().is_some(),
            when: {
                let raised = if alert.earlier_run {
                    earlier_run_label(alert.at, now, zone)
                } else {
                    raised_label(alert.at, now, zone)
                };
                match alert.outage_note(now, zone) {
                    Some(note) => format!("{raised} · {note}"),
                    None => raised,
                }
            },
            unsent: matches!(
                alert.delivery,
                super::Delivery::Off | super::Delivery::Suppressed | super::Delivery::Summarised
            )
            .then(|| alert.delivery.text()),
            replay: None,
            // A kubeconfig refusal can mask a prompt restriction. Keep only the latter
            // here, since both actions also require the live Open check below.
            investigate: investigate.or_else(|_| match super::event_prompt(&alert.event) {
                super::InvestigatePrompt::Ready(_) => Ok(()),
                super::InvestigatePrompt::Disabled(reason) => Err(reason.message().to_owned()),
            }),
        }
    }

    /// Open: not acknowledged, snoozed or not.
    fn open(&self) -> bool {
        !self.acknowledged
    }

    /// What a bulk acknowledgement covers. A suppressed one waits for its suppression to end.
    fn to_acknowledge(&self) -> bool {
        self.open() && !self.suppressed
    }

    /// A problem or outage not known to be over, acknowledged or not.
    fn active(&self) -> bool {
        self.level.needs_attention() && !self.over
    }

    /// Counted as new: open, not suppressed or snoozed, and something to act on.
    fn is_new(&self) -> bool {
        self.open() && !self.suppressed && !self.snoozed && self.active()
    }

    /// The row starts with its state when acknowledged, suppressed, snoozed or recovered.
    pub(super) fn label(&self) -> String {
        if self.acknowledged {
            format!("Acknowledged: {}", self.text)
        } else if self.suppressed {
            format!("Suppressed: {}", self.text)
        } else if self.snoozed {
            format!("Snoozed: {}", self.text)
        } else if let Some(recovered) = &self.recovered {
            format!("{recovered}: {}", self.text)
        } else {
            self.text.clone()
        }
    }
}

/// When an alert of this run was raised, as [`short_time`].
pub(super) fn raised_label(at: Timestamp, now: Timestamp, zone: &jiff::tz::TimeZone) -> String {
    format!("Raised {}", short_time(at, now, zone))
}

/// The time today, the day too before today.
pub(in crate::ui) fn short_time(
    at: Timestamp,
    now: Timestamp,
    zone: &jiff::tz::TimeZone,
) -> String {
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

/// One cluster's alerts, newest first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Group {
    /// What the cluster is called on screen.
    pub label: String,
    /// The context, while it still is the cluster that raised them.
    pub cluster: Option<Arc<str>>,
    /// The context that raised them, whatever it is now. `None` for several clusters' alerts.
    pub context: Option<Arc<str>>,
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
                let (cluster, context) = match &source {
                    Source::Cluster(context) => {
                        (Some(Arc::clone(context)), Some(Arc::clone(context)))
                    }
                    Source::Changed { context, .. } => (None, Some(Arc::clone(context))),
                    Source::Fleet => (None, None),
                };
                groups.push((
                    source,
                    Group {
                        label,
                        cluster,
                        context,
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

/// Which level of the Alerts menu a registered [`PopupMenu`] is, which decides how Left and Right
/// Arrow behave on it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MenuKind {
    /// The top-level Alerts menu: no parent, mixes regular items with submenus.
    Root,
    /// Pending Pods.
    Leaf,
}

struct RegisteredMenu {
    focus: WeakFocusHandle,
    kind: MenuKind,
}

/// The open Alerts menus whose Left/Right Arrow navigation is kept consistent across opposite-side
/// submenu layouts (each handle dies with its menu).
#[derive(Default)]
struct SettingsMenus(Vec<RegisteredMenu>);

impl Global for SettingsMenus {}

fn register_menu(focus: WeakFocusHandle, kind: MenuKind, cx: &mut Context<PopupMenu>) {
    if !cx.has_global::<SettingsMenus>() {
        cx.set_global(SettingsMenus::default());
        cx.intercept_keystrokes(handle_arrow).detach();
    }
    let menus = cx.global_mut::<SettingsMenus>();
    menus.0.retain(|m| m.focus.upgrade().is_some());
    menus.0.push(RegisteredMenu { focus, kind });
}

/// Registers a leaf submenu of the Alerts menu (such as Pending Pods) so Left Arrow leaves it and
/// Right Arrow stays in it, whichever side it opened on.
pub(super) fn register_leaf_submenu(
    menu: &PopupMenu,
    parent: WeakFocusHandle,
    cx: &mut Context<PopupMenu>,
) {
    register_menu(parent, MenuKind::Root, cx);
    register_menu(menu.focus_handle(cx).downgrade(), MenuKind::Leaf, cx);
}

fn handle_arrow(event: &KeystrokeEvent, window: &mut Window, cx: &mut App) {
    let key = &event.keystroke;
    if !matches!(key.key.as_str(), "left" | "right") || key.modifiers.modified() {
        return;
    }
    let found = {
        if !cx.has_global::<SettingsMenus>() {
            return;
        }
        let menus = cx.global_mut::<SettingsMenus>();
        menus.0.retain(|m| m.focus.upgrade().is_some());
        menus.0.iter().find_map(|m| {
            let focus = m.focus.upgrade()?;
            focus.is_focused(window).then_some((focus, m.kind))
        })
    };
    let Some((focus, kind)) = found else {
        return;
    };

    let enter = key.key == "right";
    match (kind, enter) {
        (MenuKind::Root, true) => {
            // Try both sides so entering a submenu works whether it opened right or left,
            // without ever activating a regular item in the root menu.
            focus.dispatch_action(&SelectRight, window, cx);
            if focus.is_focused(window) {
                focus.dispatch_action(&SelectLeft, window, cx);
            }
        }
        (MenuKind::Root, false) | (MenuKind::Leaf, true) => {}
        (MenuKind::Leaf, false) => {
            focus.dispatch_action(&SelectLeft, window, cx);
            if focus.is_focused(window) {
                focus.dispatch_action(&SelectRight, window, cx);
            }
        }
    }
    // Stop after dispatching actions: dispatching an action resets GPUI's propagation flag.
    cx.stop_propagation();
}

fn actions(row: Row) -> impl IntoElement + use<> {
    Button::new(SharedString::from(format!("alert-actions-{}", row.tag)))
        .xsmall()
        .label("Actions")
        .tooltip(row.text.clone())
        .tab_stop(true)
        .dropdown_menu_with_anchor(Anchor::TopRight, move |sub, window, cx| {
            menu_fit::dismiss_when_shrunk(window, cx);
            let mut open = row.can_open(cx);
            let sub = alert_menu(menu_fit::fit_menu(sub, window), &row, &open, window, cx);

            // Rebuild only when availability changes, so unrelated updates
            // don't reset selection.
            if let Some(alerts) = cx.try_global::<super::Alerts>() {
                let model = alerts.0.read(cx).model.clone();
                let row = row.clone();
                cx.observe_in(&model, window, move |menu, _, window, cx| {
                    let current = row.can_open(cx);
                    if current != open {
                        open = current;
                        menu.rebuild(window, cx, |menu, window, cx| {
                            alert_menu(menu, &row, &open, window, cx)
                        });
                    }
                })
                .detach();
            }
            sub
        })
}

/// What can be done with one alert, each entry saying only what it does.
fn alert_menu(
    mut menu: PopupMenu,
    row: &Row,
    open: &Result<(), String>,
    window: &Window,
    cx: &App,
) -> PopupMenu {
    let tag = row.tag.clone();
    menu = menu.item(match open {
        Ok(()) => {
            PopupMenuItem::new("Open").on_click(registry::on_click(OpenAlert { tag: tag.clone() }))
        }
        Err(why) => PopupMenuItem::new(format!("Open unavailable: {why}")).disabled(true),
    });
    if let Some(action) = &row.replay {
        menu = menu.item(PopupMenuItem::new("Replay").on_click(registry::on_click(action.clone())));
    }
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
    if open.is_ok()
        && !row.acknowledged
        && row.level.needs_attention()
        && let Some(workspace) = crate::ui::closing::workspace(window, cx)
    {
        menu = workspace.read(cx).alert_live_actions(menu, &tag, cx);
    }
    menu.item(match open.as_ref().and(row.investigate.as_ref()) {
        Ok(_) => PopupMenuItem::new("Investigate with agent (copies a prompt)")
            .on_click(registry::on_click(InvestigateAlert { tag })),
        Err(why) => PopupMenuItem::new(format!("Investigate unavailable: {why}")).disabled(true),
    })
}

fn age(seconds: i64) -> String {
    match seconds {
        ..=59 => "<1m".into(),
        60..3600 => format!("{}m", seconds / 60),
        3600..86400 => format!("{}h {}m", seconds / 3600, seconds / 60 % 60),
        _ => format!("{}d {}h", seconds / 86400, seconds / 3600 % 24),
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
enum FilterField {
    #[default]
    Cluster,
    Set,
    Namespace,
    Workload,
    Problem,
    Time,
    Severity,
    State,
}

impl FilterField {
    fn label(self) -> &'static str {
        match self {
            Self::Cluster => "Cluster",
            Self::Set => "Set",
            Self::Namespace => "Namespace",
            Self::Workload => "Workload",
            Self::Problem => "Problem",
            Self::Time => "Time",
            Self::Severity => "Severity",
            Self::State => "State",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub(in crate::ui) struct SetAlertFilter {
    field: FilterField,
    value: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub(in crate::ui) struct ClearAlertFilters;

#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub(in crate::ui) struct ShowAlertHistory {
    tag: String,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub(in crate::ui) struct CloseAlertHistory;

/// Open Alerts on one cluster's alerts.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub(in crate::ui) struct ShowClusterAlerts {
    /// Its context, or [`FLEET_KEY`] for the fleet-wide summaries.
    pub cluster: String,
}

impl Workspace {
    pub(in crate::ui) fn bind_alert_actions<B: registry::Bind<Self>>(bind: B) -> B {
        Self::bind_suppressed_actions(bind)
            .bind::<SetAlertFilter>(|ws, action, _, cx| {
                ws.change_alert_filters(
                    |f| {
                        if action.field == FilterField::Cluster {
                            f.context = None;
                        }
                        if let Some(value) = &action.value {
                            f.choices.insert(action.field, value.clone());
                        } else {
                            f.choices.remove(&action.field);
                        }
                    },
                    cx,
                )
            })
            .bind::<ClearAlertFilters>(|ws, _, _, cx| ws.change_alert_filters(Filters::clear, cx))
            .bind::<ShowAlertHistory>(|ws, action, _, cx| {
                ws.change_alert_filters(|f| f.history_tag = Some(action.tag.clone()), cx)
            })
            .bind::<CloseAlertHistory>(|ws, _, _, cx| {
                ws.change_alert_filters(|f| f.history_tag = None, cx)
            })
            .bind::<ShowClusterAlerts>(|ws, action, window, cx| {
                ws.open_alerts(window, cx);
                let label = match action.cluster.as_str() {
                    FLEET_KEY => FLEET_LABEL.to_owned(),
                    context => ws.cluster_names(cx).exact(context),
                };
                ws.change_alert_filters(|f| f.only_context(&action.cluster, label), cx)
            })
    }
}

struct OneContext {
    context: Option<Arc<str>>,
    /// What the Cluster filter calls it.
    label: String,
}

#[derive(Default)]
pub(in crate::ui) struct Filters {
    choices: BTreeMap<FilterField, String>,
    /// One context's alerts, whichever server raised them, or the fleet's: what Home's strip
    /// counts together.
    context: Option<OneContext>,
    /// Follow the recovery tag, even when changed identities are renumbered.
    history_tag: Option<String>,
    suppressed: suppressions::SuppressedList,
}

/// The State filter's choice: problems not known to have recovered.
const ACTIVE_ONLY: &str = "Active only";

const WINDOWS: [(&str, i64); 3] = [
    ("Last hour", 3600),
    ("Last 24 hours", 86400),
    ("Last 7 days", 7 * 86400),
];

impl Filters {
    /// Whether any filter may hide an alert.
    fn active(&self) -> bool {
        !self.choices.is_empty() || self.context.is_some()
    }

    /// Shows only the alerts of the context `key`, called `label`, or the fleet's for
    /// [`FLEET_KEY`].
    fn only_context(&mut self, key: &str, label: String) {
        self.history_tag = None;
        self.choices.clear();
        self.context = Some(OneContext {
            context: (key != FLEET_KEY).then(|| key.into()),
            label,
        });
    }

    fn clear(&mut self) {
        self.choices.clear();
        self.context = None;
    }

    /// Whether they show `row` of `group`.
    fn shows(&self, group: &Group, row: &Row) -> bool {
        (self.context.as_ref()).is_none_or(|one| one.context == group.context)
            && self.matches(&group.label, row)
    }

    fn matches(&self, cluster: &str, row: &Row) -> bool {
        self.choices.iter().all(|(&field, value)| match field {
            FilterField::Cluster => cluster == value,
            FilterField::Set => row.sets.contains(value),
            FilterField::Namespace => row.namespace.as_ref() == Some(value),
            FilterField::Workload => row.workload.as_ref() == Some(value),
            FilterField::Problem => row.problem == Some(value.as_str()),
            FilterField::Time => WINDOWS
                .iter()
                .any(|&(label, seconds)| label == value && row.age_seconds <= seconds),
            FilterField::Severity => row.level.heading() == value,
            FilterField::State => value == ACTIVE_ONLY && row.active(),
        })
    }

    fn picker(&self, field: FilterField, options: BTreeSet<String>) -> impl IntoElement + use<> {
        let current = self.choices.get(&field).cloned();
        let title = field.label();
        let one = (self.context.as_ref()).filter(|_| field == FilterField::Cluster);
        let label = (current.as_deref())
            .or(one.map(|one| one.label.as_str()))
            .unwrap_or("All");
        Button::new(SharedString::from(format!("alerts-filter-{title}")))
            .xsmall()
            .tab_stop(true)
            .label(format!("{title}: {}", middle_truncate(label, 22)))
            .dropdown_menu_with_anchor(Anchor::TopLeft, move |menu, window, cx| {
                menu_fit::dismiss_when_shrunk(window, cx);
                let mut menu = menu_fit::fit_menu(menu, window);
                for value in std::iter::once(None).chain(options.iter().cloned().map(Some)) {
                    let name = value.as_deref().unwrap_or("All");
                    menu = menu.item(
                        PopupMenuItem::new(menu_fit::shorten(
                            name,
                            menu_fit::submenu_chars(window),
                        ))
                        .checked(current == value)
                        .on_click(registry::on_click(SetAlertFilter { field, value })),
                    );
                }
                menu
            })
    }
}

/// The bulk button's words for `rows`, the ones it acknowledges: how many, whether they are all
/// there are or those a filter shows, and how many of them are snoozed.
fn acknowledge_label(rows: &[&Row], filtered: bool) -> String {
    let count = rows.len();
    let label = if filtered {
        format!("Acknowledge {count} Shown")
    } else {
        format!("Acknowledge All {count}")
    };
    match rows.iter().filter(|row| row.snoozed).count() {
        0 => label,
        n => format!("{label} (including {n} snoozed)"),
    }
}

pub(in crate::ui) fn render(
    filters: &Filters,
    recordings: &[flint_core::recordings::RecordingSummary],
    sets: &[flint_core::cluster_sets::ClusterSet],
    focus: &FocusHandle,
    cx: &Context<Workspace>,
) -> AnyElement {
    let center = cx.global::<super::Alerts>().0.read(cx);
    let groups = center.inbox(sets, recordings, cx);
    let failing = center
        .failing_text(Timestamp::now(), &jiff::tz::TimeZone::system())
        .map(|text| notice("alerts-failing", text, cx.theme().warning).test_support());
    let webhook = alert_webhook::paused(cx).map(|why| {
        let text = format!("Alert webhook paused: {why}");
        notice("alerts-webhook-paused", text, cx.theme().danger).test_support()
    });
    let model = center.model.read(cx);
    let suppressed = suppressions::entries(
        model.core().problem_suppressions(),
        &model.names(),
        sets,
        Timestamp::now(),
        &jiff::tz::TimeZone::system(),
    );
    let rows = || groups.iter().flat_map(|group| group.rows.iter());
    let mut bar = h_flex()
        .flex_wrap()
        .gap_2()
        .flex_none()
        .child(heading(center.view_count(), rows().count()))
        .children(super::menu::render_button(
            super::menu::Scope::Fleet(Reach::of(center.model.read(cx))),
            cx,
        ));
    let history = filters.history_tag.as_ref().and_then(|tag| {
        groups
            .iter()
            .position(|group| group.rows.iter().any(|row| row.tag == *tag))
    });
    if let Some(index) = history {
        let cluster = &groups[index].label;
        bar = bar.child(format!("Incident history · {cluster}")).child(
            Button::new("alerts-back")
                .xsmall()
                .tab_stop(true)
                .label("Back to Alerts")
                .on_click(registry::on_click(CloseAlertHistory)),
        );
    } else {
        bar = bar
            .child(
                filters.picker(
                    FilterField::Cluster,
                    (groups.iter().map(|g| g.label.clone()))
                        .chain(suppressed.iter().map(|s| s.cluster.clone()))
                        .collect(),
                ),
            )
            .child(filters.picker(
                FilterField::Set,
                sets.iter().map(|s| s.name.clone()).collect(),
            ))
            .child(
                filters.picker(
                    FilterField::Namespace,
                    (rows().filter_map(|r| r.namespace.clone()))
                        .chain(suppressed.iter().filter_map(|s| s.namespace.clone()))
                        .collect(),
                ),
            )
            .child(
                filters.picker(
                    FilterField::Workload,
                    (rows().filter_map(|r| r.workload.clone()))
                        .chain(suppressed.iter().filter_map(|s| s.object.clone()))
                        .collect(),
                ),
            )
            .child(
                filters.picker(
                    FilterField::Problem,
                    rows()
                        .filter_map(|r| r.problem)
                        .chain(suppressed.iter().map(|s| s.problem))
                        .map(str::to_owned)
                        .collect(),
                ),
            )
            .child(
                filters.picker(
                    FilterField::Time,
                    WINDOWS
                        .iter()
                        .map(|(label, _)| (*label).to_owned())
                        .collect(),
                ),
            )
            .child(
                filters.picker(
                    FilterField::Severity,
                    (rows().map(|r| r.level.heading()))
                        .chain(suppressed.iter().map(|s| s.severity))
                        .map(str::to_owned)
                        .collect(),
                ),
            )
            .child(filters.picker(FilterField::State, BTreeSet::from([ACTIVE_ONLY.to_owned()])))
            .child(
                Button::new("alerts-clear")
                    .xsmall()
                    .ghost()
                    .tab_stop(true)
                    .label("Clear Filters")
                    .on_click(registry::on_click(ClearAlertFilters)),
            );
        let filtered = filters.active();
        let chosen: Vec<&Row> = groups
            .iter()
            .flat_map(|group| {
                (group.rows.iter()).filter(|row| row.to_acknowledge() && filters.shows(group, row))
            })
            .collect();
        if !chosen.is_empty() {
            let acknowledge = center
                .tracker
                .bulk_action(chosen.iter().map(|row| row.tag.as_str()));
            let hidden = rows().filter(|row| row.to_acknowledge()).count() - chosen.len();
            bar = bar.child(
                Button::new("alerts-ack-all")
                    .xsmall()
                    .tab_stop(true)
                    .label(acknowledge_label(&chosen, filtered))
                    .tooltip(if hidden > 0 {
                        format!(
                            "Acknowledge only the alerts shown. {hidden} hidden by the filters \
                             stay as they are."
                        )
                    } else {
                        "Acknowledge every alert listed here".to_owned()
                    })
                    .on_click(registry::on_click(acknowledge)),
            );
        }
    }

    let mut list = v_flex()
        .id("alerts-list")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .track_scroll(&filters.suppressed.scroll)
        .gap_2();
    let mut visible = BTreeSet::new();
    for (index, mut group) in groups.into_iter().enumerate() {
        if let Some(chosen) = history {
            if chosen != index {
                continue;
            }
        } else {
            let rows = std::mem::take(&mut group.rows);
            group.rows = (rows.into_iter())
                .filter(|row| filters.shows(&group, row))
                .collect();
        }
        if group.rows.is_empty() {
            continue;
        }
        visible.extend(group.rows.iter().map(|r| r.tag.clone()));
        let choices = (group.cluster.as_ref())
            .and_then(|cluster| Choices::of(center.model.read(cx), cluster));
        list = list.child(
            h_flex()
                .flex_none()
                .flex_wrap()
                .pt_2()
                .gap_2()
                .child(group.title(80))
                .children(choices.map(Choices::heading_button)),
        );
        if history.is_none() {
            group.rows.sort_by_key(|row| (!row.is_new(), row.level));
        }
        for row in group.rows {
            let mut controls = h_flex()
                .flex_wrap()
                .gap_2()
                .text_xs()
                .child(row.level.heading())
                .child(format!("{} ago · {}", row.age, row.when))
                // Where the row does not start with it.
                .children(
                    row.recovered
                        .clone()
                        .filter(|_| row.acknowledged || row.snoozed),
                )
                .children(row.unsent.clone())
                .when_some(row.recording.clone(), |controls, recording| {
                    controls.child(
                        Button::new(SharedString::from(format!("alert-recording-{}", row.tag)))
                            .xsmall()
                            .tab_stop(true)
                            .label("Recording")
                            .on_click(registry::on_click(recording)),
                    )
                });
            if history.is_none() {
                let tag = row.tag.clone();
                controls = controls.child(
                    Button::new(SharedString::from(format!("alert-history-{}", row.tag)))
                        .xsmall()
                        .tab_stop(true)
                        .label("Incident History")
                        .on_click(registry::on_click(ShowAlertHistory { tag })),
                );
            }
            let label = row.label();
            list = list.child(
                v_flex()
                    .id(SharedString::from(format!("alert-row-{}", row.tag)))
                    .aria_label(label.clone())
                    .flex_none()
                    .gap_1()
                    .p_2()
                    .border_1()
                    .rounded_md()
                    .border_color(cx.theme().border)
                    .child(div().min_w_0().child(label))
                    .child(controls.child(actions(row)))
                    .test_support(),
            );
        }
    }
    if visible.is_empty() {
        list = list.child(if center.recent_alerts().next().is_none() {
            "No alerts recorded yet."
        } else {
            "No alerts match these filters."
        });
    } else {
        let alerts = cx.global::<super::Alerts>().0.clone();
        bar = bar.child(
            Button::new("alerts-copy-handover")
                .xsmall()
                .tab_stop(true)
                .label("Copy Handover")
                .tooltip("Copy a sanitized summary of the visible incidents")
                // not-an-action: only an explicit click copies this selection.
                .on_click(move |_, _, cx| {
                    alerts.update(cx, |center, cx| {
                        let rows = center
                            .tracker
                            .recent()
                            .filter(|r| visible.contains(&r.notification.tag))
                            .filter_map(RecentAlert::incident);
                        let text = incident_history::handover(rows.collect::<Vec<_>>().iter());
                        if !text.is_empty() {
                            cx.write_to_clipboard(ClipboardItem::new_string(text));
                            center.show_note("Handover copied", cx);
                        }
                    });
                }),
        );
    }
    if history.is_none() {
        // Below the alerts: they are what needs someone now.
        list = list.children(suppressions::render(&suppressed, filters, cx.theme()));
    }
    v_flex()
        .id("alerts-view")
        .test_support()
        .track_focus(focus)
        .size_full()
        .p_3()
        .gap_2()
        .child(bar)
        .children(webhook)
        .children(failing)
        .children(super::undo::render(cx))
        .child(list)
        .into_any_element()
}

#[cfg(test)]
mod availability_tests {
    use super::{AlertOrigin, ClusterSummary, open_on};
    #[test]
    fn open_checks_the_raising_identity_unless_it_opens_home() {
        use super::super::{AlertGoal, ConnectionState};
        use flint_core::kubeconfig::ContextInfo;

        let mut cluster = ClusterSummary {
            info: ContextInfo {
                name: "prod".into(),
                cluster: None,
                user: None,
                namespace: None,
                server: Some("https://prod.example".into()),
                proxy_url: None,
                proxy_source: None,
                source: "kubeconfig".into(),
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
        };
        let origin = AlertOrigin::of(&cluster);
        let open =
            |clusters: &[ClusterSummary]| open_on(&AlertGoal::Overview, "prod", &origin, clusters);
        assert_eq!(open(std::slice::from_ref(&cluster)), Ok(()));
        assert_eq!(open(&[]), Err("cluster is no longer in kubeconfig".into()));
        assert_eq!(open_on(&AlertGoal::Fleet, "prod", &origin, &[]), Ok(()));
        cluster.paused = true;
        assert_eq!(
            open(std::slice::from_ref(&cluster)),
            Err("cluster is paused until its kubeconfig is confirmed".into())
        );
        cluster.definition += 1;
        assert_eq!(
            open(&[cluster]),
            Err("cluster changed since this alert was raised".into())
        );
    }
}

#[cfg(test)]
#[path = "alert_inbox_tests.rs"]
mod tests;
