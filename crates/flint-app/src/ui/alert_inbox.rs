//! The inbox at the bottom of the header's Alerts menu: one submenu per cluster, named with what
//! is new on it, then its alerts by severity, each a submenu of labelled actions.
//!
//! - **Short.** The menu itself lists one entry per cluster, never one per alert. A summary of
//!   several clusters, and a context's alerts from an identity it no longer has (as Open checks
//!   it), get entries of their own, so they count against no cluster as it is now. Entries are
//!   cut to leave room for their arrow; an alert's submenu starts with its whole text.
//! - **Readable.** An action names only what it does ("Open", "Snooze 1 h"): the alert it acts
//!   on names the submenu it is in, which is what a screen reader announces on entering it.
//! - **Nothing hidden.** A cluster's submenu shows its most urgent open alerts. When it holds more, or
//!   acknowledged ones, "All N alerts" lists every one.

use std::rc::Rc;
use std::sync::Arc;

use flint_core::alerts::AlertEvent;
use flint_core::display::middle_truncate;
use flint_core::handle::ClusterSummary;
use flint_core::problems::ProblemSeverity;
use gpui_kit::base::actions::{Confirm, SelectLeft, SelectRight};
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

    /// Up to [`SHOWN_OPEN`] open alerts, unsnoozed before snoozed, then most
    /// urgent first, keeping the newest first within each level.
    pub(super) fn shown(&self) -> Vec<&Row> {
        let mut rows: Vec<&Row> = self.rows.iter().filter(|r| r.open()).collect();
        rows.sort_by_key(|r| (r.snoozed, r.level));
        rows.truncate(SHOWN_OPEN);
        rows
    }

    /// Whether "All N alerts" lists anything the submenu leaves out.
    pub(super) fn has_more(&self) -> bool {
        self.rows.len() > SHOWN_OPEN || self.rows.iter().any(|r| !r.open())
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

/// Which level of the Alerts menu a registered [`PopupMenu`] is, which decides how Left and Right
/// Arrow behave on it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MenuKind {
    /// The top-level Alerts menu: no parent, mixes regular items with submenus.
    Root,
    /// A cluster or "All N alerts" submenu: every clickable item is a submenu.
    Branch,
    /// An alert's action menu (or Pending Pods): has no submenus.
    Leaf,
}

struct RegisteredMenu {
    focus: WeakFocusHandle,
    parent: Option<WeakFocusHandle>,
    kind: MenuKind,
}

/// The open Alerts menus whose Left/Right Arrow navigation is kept consistent across opposite-side
/// submenu layouts (each handle dies with its menu).
#[derive(Default)]
struct InboxMenus(Vec<RegisteredMenu>);

impl Global for InboxMenus {}

/// Reuse an open inbox. Confirm on its trigger would close it.
pub(super) fn focus_open_inbox(window: &mut Window, cx: &mut App) -> bool {
    let root = cx.try_global::<InboxMenus>().and_then(|menus| {
        menus.0.iter().find_map(|menu| {
            let focus = menu.focus.upgrade()?;
            (menu.kind == MenuKind::Root && focus.is_rendered(window)).then_some(focus)
        })
    });
    if let Some(root) = root {
        root.focus(window, cx);
        return true;
    }
    false
}

/// Registers `menu` so Right Arrow enters and Left Arrow leaves every level of the Alerts menu
/// whichever side each submenu opens on.
///
/// In `gpui-component` 0.12, `PopupMenu::select_left` and `select_right` choose enter vs. leave
/// from the menu's own `submenu_anchor` and its parent's side independently. When the root menu
/// is anchored top right, a cluster submenu opens to the left while an alert submenu opens to the
/// right; Right Arrow in the cluster submenu then focuses the alert actions and at once hands
/// focus back to the root menu (`parent_side().is_right()`).
fn register_menu(
    menu: &PopupMenu,
    parent: Option<WeakFocusHandle>,
    kind: MenuKind,
    cx: &mut Context<PopupMenu>,
) {
    if !cx.has_global::<InboxMenus>() {
        cx.set_global(InboxMenus::default());
        cx.intercept_keystrokes(handle_arrow).detach();
    }
    let focus = menu.focus_handle(cx).downgrade();
    let menus = cx.global_mut::<InboxMenus>();
    menus.0.retain(|m| m.focus.upgrade().is_some());
    menus.0.push(RegisteredMenu {
        focus,
        parent,
        kind,
    });
}

/// Registers a leaf submenu of the Alerts menu (such as Pending Pods) so Left Arrow leaves it and
/// Right Arrow stays in it, whichever side it opened on.
pub(super) fn register_leaf_submenu(
    menu: &PopupMenu,
    parent: WeakFocusHandle,
    cx: &mut Context<PopupMenu>,
) {
    register_menu(menu, Some(parent), MenuKind::Leaf, cx);
}

fn handle_arrow(event: &KeystrokeEvent, window: &mut Window, cx: &mut App) {
    let key = &event.keystroke;
    if !matches!(key.key.as_str(), "left" | "right") || key.modifiers.modified() {
        return;
    }
    let found = {
        if !cx.has_global::<InboxMenus>() {
            return;
        }
        let menus = cx.global_mut::<InboxMenus>();
        menus.0.retain(|m| m.focus.upgrade().is_some());
        menus.0.iter().find_map(|m| {
            let focus = m.focus.upgrade()?;
            focus.is_focused(window).then(|| {
                (
                    focus,
                    m.parent.as_ref().and_then(WeakFocusHandle::upgrade),
                    m.kind,
                )
            })
        })
    };
    let Some((focus, parent, kind)) = found else {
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
        (MenuKind::Branch, true) => {
            // Every clickable entry in a branch menu is a submenu, and Confirm enters it
            // unconditionally without consulting `submenu_anchor` or `parent_side`.
            focus.dispatch_action(&Confirm { secondary: false }, window, cx);
        }
        (MenuKind::Branch, false) => {
            focus.dispatch_action(&SelectLeft, window, cx);
            if parent.as_ref().is_some_and(|p| !p.is_focused(window)) {
                let stayed_here = focus.is_focused(window);
                focus.dispatch_action(&SelectRight, window, cx);
                if stayed_here {
                    // Opposite-side branch: `SelectRight` focused the open child before returning
                    // to `parent`, leaving the child's first item selected. Clear any rendered
                    // leaf child and keep focus on `parent`.
                    let leaf_children: Vec<FocusHandle> = cx
                        .try_global::<InboxMenus>()
                        .map(|menus| {
                            menus
                                .0
                                .iter()
                                .filter(|m| m.kind == MenuKind::Leaf)
                                .filter(|m| {
                                    m.parent
                                        .as_ref()
                                        .and_then(WeakFocusHandle::upgrade)
                                        .is_some_and(|p| p == focus)
                                })
                                .filter_map(|m| m.focus.upgrade())
                                .filter(|h| h.is_rendered(window))
                                .collect()
                        })
                        .unwrap_or_default();
                    for child in leaf_children {
                        child.dispatch_action(&SelectLeft, window, cx);
                    }
                    if let Some(parent) = &parent {
                        parent.focus(window, cx);
                    }
                }
            }
        }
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

/// Adds a submenu per cluster in `groups` to `menu`. Every submenu stays inside the window, as
/// the menu does, and scrolls when it is taller.
pub(super) fn add_groups(
    mut menu: PopupMenu,
    groups: Vec<Group>,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    register_menu(&menu, None, MenuKind::Root, cx);
    let root = menu.focus_handle(cx).downgrade();
    let most = menu_fit::submenu_chars(window);
    for group in groups {
        let group = Rc::new(group);
        let root = root.clone();
        menu = menu.submenu(group.title(most), window, cx, move |sub, window, cx| {
            let sub = menu_fit::fit_menu(sub, window);
            register_menu(&sub, Some(root.clone()), MenuKind::Branch, cx);
            cluster_menu(sub, &group, window, cx)
        });
    }
    menu
}

/// A cluster's submenu: its [`Group::shown`] alerts by level, then every alert when there are more.
fn cluster_menu(
    mut menu: PopupMenu,
    group: &Rc<Group>,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let cluster = menu.focus_handle(cx).downgrade();
    let shown = group.shown();
    if shown.is_empty() {
        menu = menu.label("Nothing open");
    }
    menu = add_by_level(menu, &cluster, shown.into_iter(), window, cx);
    if group.has_more() {
        let all = Rc::clone(group);
        menu = menu.separator().submenu(
            format!("All {} alerts", group.rows.len()),
            window,
            cx,
            move |sub, window, cx| {
                let sub = menu_fit::fit_menu(sub, window);
                let all_focus = sub.focus_handle(cx).downgrade();
                register_menu(&sub, Some(cluster.clone()), MenuKind::Branch, cx);
                add_by_level(sub, &all_focus, all.rows.iter(), window, cx)
            },
        );
    }
    menu
}

/// Adds `rows`, under a heading per level, most urgent first and newest first within a level.
fn add_by_level<'a>(
    mut menu: PopupMenu,
    parent: &WeakFocusHandle,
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
        let parent = parent.clone();
        let label = menu_fit::shorten(&row.label(), menu_fit::submenu_chars(window));
        menu = menu.submenu(label, window, cx, move |sub, window, cx| {
            let mut open = row.can_open(cx);
            let sub = alert_menu(menu_fit::fit_menu(sub, window), &row, &open);
            register_menu(&sub, Some(parent.clone()), MenuKind::Leaf, cx);
            // PopupMenu builds even hidden leaves immediately. Rebuild in place only
            // when availability changes, so unrelated updates don't reset selection.
            if let Some(alerts) = cx.try_global::<super::Alerts>() {
                let model = alerts.0.read(cx).model.clone();
                let row = row.clone();
                cx.observe_in(&model, window, move |menu, _, window, cx| {
                    let current = row.can_open(cx);
                    if current != open {
                        open = current;
                        menu.rebuild(window, cx, |menu, _, _| alert_menu(menu, &row, &open));
                    }
                })
                .detach();
            }
            sub
        });
    }
    menu
}

/// What can be done with one alert, each entry saying only what it does.
fn alert_menu(mut menu: PopupMenu, row: &Row, open: &Result<(), String>) -> PopupMenu {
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
    menu = menu.item(match open {
        Ok(()) => {
            PopupMenuItem::new("Open").on_click(registry::on_click(OpenAlert { tag: tag.clone() }))
        }
        Err(why) => PopupMenuItem::new(format!("Open unavailable: {why}")).disabled(true),
    });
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
    menu.item(match open.as_ref().and(row.investigate.as_ref()) {
        Ok(_) => PopupMenuItem::new("Investigate with agent (copies a prompt)")
            .on_click(registry::on_click(InvestigateAlert { tag })),
        Err(why) => PopupMenuItem::new(format!("Investigate unavailable: {why}")).disabled(true),
    })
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
