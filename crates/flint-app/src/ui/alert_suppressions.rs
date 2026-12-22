//! The Suppressed list of the Alerts view: every suppression in force, below the alerts, each with
//! when it ends and a button to end it now. The counts of suppressed problems on Home, the set
//! dashboard and the overview open it.

// module-tests: alert_suppressions_tests.rs

use flint_core::alerts::alert_kind;
use flint_core::cluster_sets::ClusterSet;
use flint_core::display::{ClusterNames, single_line};
use flint_core::problems::ProblemSubject;
use flint_core::suppressions::{Scope, Suppression, namespace};
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Sizable as _, Theme, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde::Deserialize;

use super::{FilterField, Filters, Level, age, short_time};
use crate::ui::dashboard::overview::subject_label;
use crate::ui::focus::cycle_focus_within;
use crate::ui::registry::{self, Bind};
use crate::ui::workspace::Workspace;

/// How many rows a folded list shows.
const FOLDED_ROWS: usize = 5;

/// Open Alerts at the list of what is suppressed, with no filter hiding any of it.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub(in crate::ui) struct ShowSuppressed;

/// Show every suppression in Alerts, or only the first ones.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub(in crate::ui) struct ToggleSuppressed;

/// End a suppression before it expires: its problems count and alert again.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub(in crate::ui) struct EndSuppression {
    /// [`Suppression::id`].
    pub suppression: String,
}

/// Opens the list from a count of suppressed problems.
pub(in crate::ui) fn show_button(id: &'static str) -> Button {
    Button::new(id)
        .xsmall()
        .ghost()
        .label("Show Suppressed")
        .tooltip("Show what is suppressed in Alerts, until when, and end it")
        .on_click(registry::on_click(ShowSuppressed))
}

/// The list's own state while Alerts is open.
pub(super) struct SuppressedList {
    expanded: bool,
    /// Bring it into view once it is drawn.
    reveal: bool,
    /// Alerts scrolls with this.
    pub(super) scroll: ScrollHandle,
    anchor: ScrollAnchor,
    focus: Option<FocusHandle>,
}

impl Default for SuppressedList {
    fn default() -> Self {
        let scroll = ScrollHandle::new();
        Self {
            expanded: false,
            reveal: false,
            anchor: ScrollAnchor::for_handle(scroll.clone()),
            scroll,
            focus: None,
        }
    }
}

/// One suppression as the list shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Entry {
    id: String,
    pub(super) cluster: String,
    sets: Vec<String>,
    pub(super) namespace: Option<String>,
    /// The object it names. `None` when it can be about any workload the filter may name: one
    /// that covers a namespace, or a pod, whose controller the rule does not say.
    pub(super) object: Option<String>,
    /// As an alert of it says it: some kinds of problem share one alert.
    pub(super) problem: &'static str,
    pub(super) severity: &'static str,
    text: String,
    until: String,
}

impl Entry {
    fn of(
        rule: &Suppression,
        names: &ClusterNames,
        sets: &[ClusterSet],
        now: Timestamp,
        zone: &TimeZone,
    ) -> Self {
        let (target, object) = match &rule.scope {
            Scope::Object(subject) => (subject_label(subject), object_name(subject)),
            Scope::Owner { namespace, owner } => (
                if namespace.is_empty() {
                    format!("{} {}", owner.kind, owner.name)
                } else {
                    format!("{} {} in {namespace}", owner.kind, owner.name)
                },
                Some(owner.name.clone()),
            ),
            Scope::Namespace(ns) => (format!("Namespace {ns}"), None),
        };
        let kind = alert_kind(rule.kind);
        let cluster = names.exact(&rule.cluster);
        let text = format!(
            "{cluster} · {target} · {} · {} by {}",
            rule.summary(),
            rule.reason,
            rule.who
        );
        let left = rule.expires_at.duration_since(now).as_secs().max(0);
        Self {
            id: rule.id(),
            sets: sets
                .iter()
                .filter(|set| {
                    (set.members.iter()).any(|pin| pin.matches(&rule.cluster, &rule.server))
                })
                .map(|set| set.name.clone())
                .collect(),
            namespace: match &rule.scope {
                Scope::Object(subject) => namespace(subject).map(str::to_owned),
                Scope::Owner { namespace, .. } => {
                    Some(namespace.clone()).filter(|ns| !ns.is_empty())
                }
                Scope::Namespace(ns) => Some(ns.clone()),
            },
            object,
            problem: kind.summary(),
            severity: Level::from(kind.severity()).heading(),
            text: single_line(&text),
            until: format!(
                "Until {} ({} left)",
                short_time(rule.expires_at, now, zone),
                age(left)
            ),
            cluster,
        }
    }

    /// Whether `filters` keep it. The time filter is about when an alert was raised, so it hides
    /// no suppression, and a whole namespace covers every workload in it.
    fn matches(&self, filters: &Filters) -> bool {
        filters.choices.iter().all(|(field, value)| match field {
            FilterField::Cluster => self.cluster == *value,
            FilterField::Set => self.sets.contains(value),
            FilterField::Namespace => self.namespace.as_ref() == Some(value),
            FilterField::Workload => self.object.as_ref().is_none_or(|object| object == value),
            FilterField::Problem => self.problem == value,
            FilterField::Severity => self.severity == value,
            FilterField::Time => true,
        })
    }
}

fn object_name(subject: &ProblemSubject) -> Option<String> {
    Some(match subject {
        ProblemSubject::Container { .. } | ProblemSubject::Pod { .. } => return None,
        ProblemSubject::Node { name, .. }
        | ProblemSubject::Job { name, .. }
        | ProblemSubject::Workload { name, .. }
        | ProblemSubject::Scaler { name, .. }
        | ProblemSubject::GitOps { name, .. }
        | ProblemSubject::HelmRelease { name, .. } => name.clone(),
        ProblemSubject::ExternalSecrets(subject) => subject.name.clone(),
    })
}

/// Every suppression in force, the first to end first.
pub(super) fn entries(
    mut rules: Vec<Suppression>,
    names: &ClusterNames,
    sets: &[ClusterSet],
    now: Timestamp,
    zone: &TimeZone,
) -> Vec<Entry> {
    rules.sort_by_key(|rule| rule.expires_at);
    rules
        .iter()
        .map(|rule| Entry::of(rule, names, sets, now, zone))
        .collect()
}

/// The list's heading: how many suppressions are in force, each of which can hide any number of
/// problems, and how many of them the filters keep.
fn heading(kept: usize, all: usize) -> String {
    let noun = if all == 1 {
        "suppression"
    } else {
        "suppressions"
    };
    if kept == all {
        format!("{all} {noun} in force")
    } else {
        format!("{kept} of {all} {noun} in force match these filters")
    }
}

/// `None` while nothing is suppressed.
pub(super) fn render(entries: &[Entry], filters: &Filters, theme: &Theme) -> Option<AnyElement> {
    if entries.is_empty() {
        return None;
    }
    let list = &filters.suppressed;
    let kept: Vec<&Entry> = entries.iter().filter(|e| e.matches(filters)).collect();
    let shown = if list.expanded {
        kept.len()
    } else {
        kept.len().min(FOLDED_ROWS)
    };
    let title = heading(kept.len(), entries.len());
    let toggle = (kept.len() > FOLDED_ROWS).then(|| {
        Button::new("alerts-suppressed-toggle")
            .xsmall()
            .ghost()
            .tab_stop(true)
            .label(if list.expanded {
                format!("Show Only the First {FOLDED_ROWS}")
            } else {
                format!("Show All {} Suppressions", kept.len())
            })
            .on_click(registry::on_click(ToggleSuppressed))
    });
    let rows = kept.into_iter().take(shown).map(|entry| row(entry, theme));
    Some(
        v_flex()
            .id("alerts-suppressed")
            .aria_label(title.clone())
            .when_some(list.focus.as_ref(), |el, focus| el.track_focus(focus))
            .anchor_scroll(Some(list.anchor.clone()))
            .flex_none()
            .pt_2()
            .gap_2()
            .child(title)
            .children(rows)
            .children(toggle.map(|button| h_flex().child(button)))
            .test_support()
            .into_any_element(),
    )
}

fn row(entry: &Entry, theme: &Theme) -> impl IntoElement + use<> {
    let end = EndSuppression {
        suppression: entry.id.clone(),
    };
    v_flex()
        .id(SharedString::from(format!("suppression-{}", entry.id)))
        .aria_label(format!("{}. {}", entry.text, entry.until))
        .flex_none()
        .gap_1()
        .p_2()
        .border_1()
        .rounded_md()
        .border_color(theme.border)
        .child(div().min_w_0().text_sm().child(entry.text.clone()))
        .child(
            h_flex()
                .flex_wrap()
                .gap_2()
                .text_xs()
                .child(
                    div()
                        .text_color(theme.muted_foreground)
                        .child(entry.until.clone()),
                )
                .child(
                    Button::new(SharedString::from(format!("end-suppression-{}", entry.id)))
                        .xsmall()
                        .tab_stop(true)
                        .label("End Suppression")
                        .accessibility_label(format!("End suppression: {}", entry.text))
                        .tooltip("Count this problem and alert on it again from now on")
                        .on_click(registry::on_click(end)),
                ),
        )
        .test_support()
}

impl Workspace {
    pub(super) fn bind_suppressed_actions<B: Bind<Self>>(bind: B) -> B {
        bind.bind::<ShowSuppressed>(|ws, _, window, cx| ws.show_suppressed(window, cx))
            .bind::<ToggleSuppressed>(|ws, _, _, cx| {
                ws.change_alert_filters(|f| f.suppressed.expanded = !f.suppressed.expanded, cx);
            })
            .bind::<EndSuppression>(|ws, action, _, cx| ws.end_suppression(action, cx))
    }

    fn show_suppressed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_alerts(window, cx);
        // With none in force there is no list to go to, and focus stays on the view.
        let any = cx
            .try_global::<super::super::Alerts>()
            .is_some_and(|alerts| {
                let core = alerts.0.read(cx).model.read(cx).core();
                !core.problem_suppressions().is_empty()
            });
        let focus = cx.focus_handle();
        self.change_alert_filters(
            |filters| {
                filters.choices.clear();
                filters.history_tag = None;
                let list = &mut filters.suppressed;
                list.focus.get_or_insert(focus);
                (list.expanded, list.reveal) = (true, any);
            },
            cx,
        );
    }

    /// Called as the workspace draws: once this frame is laid out, scrolls to the list if a count
    /// asked for it, with focus on its first button.
    pub(in crate::ui) fn reveal_suppressed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(filters) = self.alert_filters_mut() else {
            return;
        };
        let list = &mut filters.suppressed;
        if !std::mem::take(&mut list.reveal) {
            return;
        }
        let (anchor, focus) = (list.anchor.clone(), list.focus.clone());
        cx.defer_in(window, move |_, window, cx| {
            if let Some(focus) = focus {
                window.focus(&focus, cx);
                cycle_focus_within(&focus, true, window, cx);
            }
            crate::ui::home::jump(&anchor, window, cx);
        });
    }

    fn end_suppression(&mut self, action: &EndSuppression, cx: &mut Context<Self>) {
        let Some(alerts) = cx.try_global::<super::super::Alerts>() else {
            return;
        };
        let center = alerts.0.clone();
        let rules = center.read(cx).model.read(cx).core().problem_suppressions();
        // One that ended already, or was replaced, is off the list once it is drawn again.
        let Some(rule) = rules.into_iter().find(|r| r.id() == action.suppression) else {
            cx.notify();
            return;
        };
        let saved = center.update(cx, |center, cx| center.end_suppression(rule, cx));
        cx.spawn(async move |ws, cx| {
            let saved = saved.recv().await.unwrap_or(false);
            let _ = ws.update(cx, |ws, cx| {
                if !saved {
                    ws.refuse(SAVE_FAILED.into(), cx);
                }
                cx.notify();
            });
        })
        .detach();
    }
}

/// Why a suppression could not be saved or ended.
pub(in crate::ui) const SAVE_FAILED: &str =
    "Could not save suppressions.toml. Check the file and its permissions.";

#[cfg(test)]
#[path = "alert_suppressions_tests.rs"]
mod tests;
