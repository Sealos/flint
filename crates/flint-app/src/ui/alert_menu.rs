//! The Alerts button of a header and the per-cluster alert choices (#1395).
//!
//! The button says what holds where it is drawn ([`Scope`]). A choice for one cluster is only
//! ever offered under that cluster's name, and is refused if the context has moved to another
//! server since the menu was drawn.

// module-tests: alert_menu_tests.rs

use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_kit::*;

use flint_core::display::middle_truncate;
use flint_core::keep_watching::{KeepWatchView, KeepWatching};

use super::{
    Alerts, COVERAGE, ClusterAlertChoice, NOT_COVERED, SetClusterAlerts, ShowAlerts,
    ToggleDesktopNotifications,
};
use crate::ui::alert_reach::{self, Alerting, Reach};
use crate::ui::clusters::ClustersModel;
use crate::ui::settings_view::{Section, ShowSettingsSection};
use crate::ui::shown_server::ShownServer;
use crate::ui::{alert_webhook, menu_fit, pending_threshold, registry};

/// The most clusters that will not alert the menu names. Settings > Alerts names all of them.
const MOST_NAMED: usize = 10;

/// The button's words while `settings.toml` is not in force.
const PAUSED: &str = "Alerts: paused";

/// The button's words where [`Scope::left_to_tooltip`] has a reason, as a set's bar says it.
const NOT_NOW: &str = "Alerts: on, but not now";

/// A member of the open set, for its header's menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::ui) struct SetMember {
    pub cluster: String,
    /// It still is what the set opened.
    pub current: bool,
}

/// What a header with the Alerts button is about.
#[derive(Clone, Debug)]
pub(in crate::ui) enum Scope {
    /// Every cluster: Home and Alerts. The menu changes only what holds for all.
    Fleet(Reach),
    /// One cluster: its state, and its own choices.
    Cluster(String),
    /// The open set: each member by name.
    Set(Vec<SetMember>),
}

impl Scope {
    /// The button's words for whether alerts work here.
    fn setting(&self, model: &ClustersModel) -> String {
        match self {
            Self::Fleet(reach) => reach.header(),
            Self::Cluster(cluster) => match Alerting::named(model, cluster) {
                Alerting::On => "Alerts: on here".to_owned(),
                Alerting::But(why) => format!("Alerts: on here, but {}", why.text()),
                Alerting::Off { .. } => "Alerts: off here".to_owned(),
                Alerting::Paused => PAUSED.to_owned(),
                Alerting::NotWatched => "Alerts: off here, not watched".to_owned(),
            },
            Self::Set(members) => alert_reach::several(
                &member_states(members, model),
                alert_reach::global_on(model),
                model.alerts_blocked,
                "members",
            ),
        }
    }

    /// Why alerts that are on here can't work now, in a header that also names what is open. The
    /// button is then short and leaves this to its tooltip: the reason would push the cluster's
    /// name out.
    fn left_to_tooltip(&self, model: &ClustersModel) -> Option<&'static str> {
        match self {
            Self::Fleet(_) => None,
            Self::Cluster(cluster) => match Alerting::named(model, cluster) {
                Alerting::But(why) => Some(why.text()),
                _ => None,
            },
            Self::Set(members) => (model.alerts_blocked)
                .filter(|_| member_states(members, model).iter().any(|s| s.wanted())),
        }
    }

    fn tooltip(&self, model: &ClustersModel) -> String {
        let Self::Cluster(cluster) = self else {
            return match self.left_to_tooltip(model) {
                Some(why) => format!(
                    "Alerts are on, but {why}: a new problem on a member posts no notification now."
                ),
                None => "Desktop notifications for problems on watched clusters".to_owned(),
            };
        };
        let now = match Alerting::named(model, cluster) {
            Alerting::On => {
                "A new problem on this cluster posts a desktop notification.".to_owned()
            }
            Alerting::But(why) => format!(
                "Alerts are on for this cluster, but {}: a new problem posts no notification now.",
                why.text()
            ),
            Alerting::Paused => "Alerts are paused until settings.toml applies again.".to_owned(),
            Alerting::Off { .. } => {
                "A new problem on this cluster is listed in Alerts and posts no notification."
                    .to_owned()
            }
            Alerting::NotWatched => {
                "This cluster is not watched, so no new problem on it is found.".to_owned()
            }
        };
        format!("{now} {}", after_leaving(model.keep_watching(cluster)))
    }
}

/// Whether each member alerts. The menu says why one that changed is not covered: nothing of it
/// is known here.
fn member_states(members: &[SetMember], model: &ClustersModel) -> Vec<Alerting> {
    (members.iter())
        .map(|member| match member.current {
            true => Alerting::named(model, &member.cluster),
            false => Alerting::NotWatched,
        })
        .collect()
}

/// Whether a cluster's problems are still found once another cluster is selected.
fn after_leaving(view: Option<&KeepWatchView>) -> &'static str {
    if view.is_some_and(|v| v.status == KeepWatching::Watching && v.connect_failure.is_some()) {
        return "It is kept watching, but can't be reached: new problems are not found after you leave \
                it until it can.";
    }
    match view.map(|view| view.status) {
        None | Some(KeepWatching::Off) => {
            "It is not kept watching: new problems are no longer found after you leave it."
        }
        Some(KeepWatching::Watching) => {
            "It is kept watching: new problems are still found after you leave it."
        }
        Some(KeepWatching::SignInNeeded | KeepWatching::NeedsConfirming) => {
            "It is kept watching but needs a sign-in: new problems are not found after you leave \
             it until then."
        }
        Some(KeepWatching::Paused) => {
            "Watching it is paused: new problems are not found after you leave it."
        }
    }
}

/// One cluster's alert choices, as a menu offers them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::ui) struct Choices {
    cluster: String,
    /// Its name as shown.
    shown: String,
    /// The server the menu was drawn for.
    server: ShownServer,
    own: ClusterAlertChoice,
    default_on: bool,
    state: Alerting,
    /// A choice is saved for the cluster's server, in a `settings.toml` that can be read.
    can_save: bool,
}

impl Choices {
    pub(in crate::ui) fn of(model: &ClustersModel, cluster: &str) -> Option<Self> {
        let summary = model.clusters.iter().find(|c| c.info.name == cluster)?;
        let server = summary.info.server.as_deref();
        Some(Self {
            cluster: cluster.to_owned(),
            shown: model.names().exact(cluster),
            server: ShownServer::of(summary),
            own: ClusterAlertChoice::of(model.settings.cluster_alerts_choice(cluster, server)),
            default_on: alert_reach::global_on(model),
            state: Alerting::of(model, summary),
            can_save: server.is_some() && model.settings_error.is_none(),
        })
    }

    fn state(&self) -> String {
        format!("Alerts {}", self.state.words())
    }

    /// Adds the choices to `menu`, which names the cluster.
    pub(in crate::ui) fn add_to(&self, menu: PopupMenu) -> PopupMenu {
        let default = if self.default_on { "on" } else { "off" };
        [
            (
                format!("Use the default ({default})"),
                ClusterAlertChoice::Default,
            ),
            ("Alerts on".to_owned(), ClusterAlertChoice::On),
            ("Alerts off".to_owned(), ClusterAlertChoice::Off),
        ]
        .into_iter()
        .fold(menu, |menu, (text, choice)| {
            menu.item(
                PopupMenuItem::new(text)
                    .checked(self.own == choice)
                    .disabled(!self.can_save)
                    .on_click(registry::on_click(SetClusterAlerts {
                        cluster: self.cluster.clone(),
                        choice,
                        shown: Some(self.server.clone()),
                    })),
            )
        })
    }

    /// Adds them as a submenu called `title`.
    pub(in crate::ui) fn submenu(
        self,
        title: String,
        menu: PopupMenu,
        window: &mut Window,
        cx: &mut Context<PopupMenu>,
    ) -> PopupMenu {
        let parent = menu.focus_handle(cx).downgrade();
        menu.submenu(title, window, cx, move |sub, _, cx| {
            super::register_leaf_submenu(&sub, parent.clone(), cx);
            self.add_to(sub.label(self.shown.clone()))
        })
    }

    /// The control on a cluster's heading in Alerts: its state, and a menu to change it.
    pub(super) fn heading_button(self) -> impl IntoElement + use<> {
        Button::new(SharedString::from(format!(
            "alerts-cluster-{}",
            self.cluster
        )))
        .xsmall()
        .ghost()
        .tab_stop(true)
        .label(self.state())
        .accessibility_label(format!("{} for {}", self.state(), self.shown))
        .tooltip(format!("Desktop notifications for {}", self.shown))
        .dropdown_menu_with_anchor(Anchor::TopLeft, move |menu, window, cx| {
            menu_fit::dismiss_when_shrunk(window, cx);
            let menu = menu_fit::fit_menu(menu, window).label(self.shown.clone());
            self.add_to(menu)
        })
    }
}

/// The header's notifications menu: the setting, what it covers, what the OS last answered, and
/// a link to Alerts. `None` in a window without a running center.
pub(in crate::ui) fn render_button(scope: Scope, cx: &App) -> Option<impl IntoElement + use<>> {
    let center = cx.try_global::<Alerts>()?.0.clone();
    let state = center.read(cx);
    let model = state.model.read(cx);
    let setting = match state.failing_since {
        _ if model.settings_error.is_some() => PAUSED.to_owned(),
        Some(_) => "Alerts: checks failing".to_owned(),
        None if scope.left_to_tooltip(model).is_some() => NOT_NOW.to_owned(),
        None => scope.setting(model),
    };
    let label: SharedString = match (state.note, state.tracker.unacknowledged_count()) {
        (Some(note), 0) => note.into(),
        (Some(note), count) => format!("{note} ({count})").into(),
        (None, 0) => setting.into(),
        (None, count) => format!("{setting} ({count})").into(),
    };
    Some(
        Button::new("alerts-menu")
            .xsmall()
            .ghost()
            .label(label)
            .tab_stop(true)
            .tooltip(scope.tooltip(model))
            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, window, cx| {
                menu_fit::dismiss_when_shrunk(window, cx);
                let state = center.read(cx);
                let model = state.model.read(cx);
                let one = match &scope {
                    Scope::Cluster(cluster) => Some(cluster.as_str()),
                    Scope::Fleet(_) | Scope::Set(_) => None,
                };
                let pending = pending_threshold::PendingChoices::of(model, one);
                let mut menu = menu_fit::fit_menu(menu, window)
                    .item(
                        PopupMenuItem::new("Desktop notifications")
                            .checked(alert_reach::global_on(model))
                            .on_click(registry::on_click(ToggleDesktopNotifications)),
                    )
                    .label(COVERAGE)
                    .label(NOT_COVERED);
                if let Some(paused) = alert_webhook::paused(cx) {
                    menu = menu.label(format!("Alert webhook paused: {paused}"));
                }
                let menu = pending_threshold::submenu(menu, pending, window, cx);
                let menu = scope_items(menu, &scope, center.read(cx).model.clone(), window, cx);
                let menu = match &center.read(cx).delivery {
                    Some(delivery) => menu.separator().label(delivery.text()),
                    None => menu,
                };
                menu.separator().item(
                    PopupMenuItem::new("Show Alerts").on_click(registry::on_click(ShowAlerts)),
                )
            }),
    )
}

/// The part of the menu about the clusters of `scope`.
fn scope_items(
    menu: PopupMenu,
    scope: &Scope,
    model: Entity<ClustersModel>,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    match scope {
        Scope::Fleet(reach) => {
            let named: Vec<_> = reach.exceptions().collect();
            if named.is_empty() {
                return menu;
            }
            let menu = (named.iter().take(MOST_NAMED)).fold(menu.separator(), |menu, cluster| {
                menu.label(format!(
                    "{}: alerts {}",
                    cluster.shown,
                    cluster.state.words()
                ))
            });
            let rest = named.len().saturating_sub(MOST_NAMED);
            let menu = if rest > 0 {
                menu.label(format!("{rest} more that will not alert"))
            } else {
                menu
            };
            menu.item(
                PopupMenuItem::new("Show in Settings").on_click(registry::on_click(
                    ShowSettingsSection {
                        section: Section::Alerts,
                    },
                )),
            )
        }
        Scope::Cluster(cluster) => match Choices::of(model.read(cx), cluster) {
            // With its state: the button can leave the reason out.
            Some(choices) => {
                let menu = menu.separator().label(choices.shown.clone());
                choices.add_to(menu.label(choices.state()))
            }
            None => menu,
        },
        Scope::Set(members) => {
            let names = model.read(cx).names();
            let most = menu_fit::submenu_chars(window);
            members.iter().fold(menu.separator(), |menu, member| {
                let choices = (member.current)
                    .then(|| Choices::of(model.read(cx), &member.cluster))
                    .flatten();
                match choices {
                    Some(choices) => {
                        let state = format!("alerts {}", choices.state.words());
                        // Cut in its middle: the end tells clusters apart. The submenu has it whole.
                        let room = most.saturating_sub(state.len() + 2).max(8);
                        let name = middle_truncate(&choices.shown, room);
                        choices.submenu(format!("{name}: {state}"), menu, window, cx)
                    }
                    None => menu.label(format!(
                        "{}: {}",
                        names.exact(&member.cluster),
                        crate::ui::set_watch::MEMBER_CHANGED
                    )),
                }
            })
        }
    }
}

#[cfg(test)]
#[path = "alert_menu_tests.rs"]
pub(in crate::ui) mod tests;
