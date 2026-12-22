//! Which watched clusters will alert, and why the others will not (#1395): one answer for the
//! header's Alerts button, Home, the sidebar and Settings > Alerts.
//!
//! The watched clusters are those Home calls watched ([`home::plan`]): kept watching, or read as
//! the selected cluster or an open set's member. Whether one posts alerts is its own choice, else
//! the global one, and nothing posts while `settings.toml` cannot be read.

// module-tests: alert_reach_tests.rs

use flint_core::handle::ClusterSummary;
use flint_core::keep_watching::KeepWatching;
use flint_core::settings::Settings;
use gpui_kit::App;

use super::alert_center::Alerts;
use super::clusters::{ClustersModel, Coverage};
use super::dashboard::cluster_card::ReadPhase;
use super::home;

/// Whether alerts are on for clusters without a choice of their own.
pub(super) fn global_on(model: &ClustersModel) -> bool {
    model.settings_error.is_none()
        && model
            .settings
            .global_alerts_while(model.any_kept_watching())
            .is_on()
}

/// Whether `cluster` posts desktop alerts by the settings in force.
pub(super) fn alerts_on(model: &ClustersModel, cluster: &ClusterSummary) -> bool {
    model.settings_error.is_none()
        && model.settings.alerts_on_while(
            &cluster.info.name,
            cluster.info.server.as_deref(),
            model.any_kept_watching(),
        )
}

/// Whether `cluster`'s own choice turns its alerts off.
fn off_by_choice(settings: &Settings, cluster: &ClusterSummary) -> bool {
    settings.cluster_alerts_choice(&cluster.info.name, cluster.info.server.as_deref())
        == Some(false)
}

/// Whether `cluster` is watched, as Home counts it.
fn watched(model: &ClustersModel, cluster: &ClusterSummary, coverage: &Coverage) -> bool {
    coverage.watching()
        || (model.keep_watching(&cluster.info.name))
            .is_some_and(|view| view.status != KeepWatching::Off)
}

/// What the sidebar says of a watched cluster's alerts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RowAlerts {
    pub on: bool,
    /// Off by its own choice while alerts are on in general: the row is marked.
    pub marked: bool,
}

impl RowAlerts {
    /// `None` for a cluster that is not watched: it has no alerts to be on or off.
    pub(super) fn of(
        model: &ClustersModel,
        cluster: &ClusterSummary,
        coverage: &Coverage,
    ) -> Option<Self> {
        watched(model, cluster, coverage).then(|| Self {
            on: alerts_on(model, cluster),
            marked: global_on(model) && off_by_choice(&model.settings, cluster),
        })
    }

    /// Its line in the row's tooltip.
    pub(super) fn text(self) -> &'static str {
        if self.on { "Alerts on" } else { "Alerts off" }
    }
}

/// A watched cluster and whether it posts alerts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct WatchedCluster {
    pub cluster: String,
    /// Its name as shown.
    pub shown: String,
    pub on: bool,
}

/// The alert setting of every watched cluster.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Reach {
    /// Alerts are on for clusters without a choice of their own.
    pub global: bool,
    /// In sidebar order.
    pub watched: Vec<WatchedCluster>,
}

impl Reach {
    pub(super) fn of(model: &ClustersModel) -> Self {
        let ids: Vec<&str> = (model.clusters.iter())
            .filter(|cluster| watched(model, cluster, &model.coverage(cluster)))
            .map(|cluster| cluster.info.name.as_str())
            .collect();
        Self::over(model, ids)
    }

    /// [`Self::of`], with the watched clusters already known.
    pub(super) fn over<'a>(
        model: &ClustersModel,
        watched: impl IntoIterator<Item = &'a str>,
    ) -> Self {
        let names = model.names();
        let watched = watched
            .into_iter()
            .filter_map(|id| model.clusters.iter().find(|c| c.info.name == id))
            .map(|cluster| WatchedCluster {
                cluster: cluster.info.name.clone(),
                shown: names.exact(&cluster.info.name),
                on: alerts_on(model, cluster),
            })
            .collect();
        Self {
            global: global_on(model),
            watched,
        }
    }

    fn on(&self) -> usize {
        self.watched.iter().filter(|cluster| cluster.on).count()
    }

    /// The watched clusters that post no alerts, named only while others would lead one to
    /// expect them: with alerts off everywhere the header says it.
    pub(super) fn muted(&self) -> impl Iterator<Item = &WatchedCluster> {
        let expected = self.global || self.on() > 0;
        (self.watched.iter()).filter(move |cluster| expected && !cluster.on)
    }

    pub(super) fn is_muted(&self, cluster: &str) -> bool {
        self.muted().any(|muted| muted.cluster == cluster)
    }

    /// The header's words on a page about every cluster.
    pub(super) fn header(&self) -> String {
        let (on, all) = (self.on(), self.watched.len());
        match (self.global, all) {
            (true, 0) => "Alerts: on, no cluster watched".to_owned(),
            (false, _) if on == 0 => "Alerts: off".to_owned(),
            _ if on == all => "Alerts: on".to_owned(),
            _ => format!("Alerts on for {on} of {all} watched"),
        }
    }
}

/// Why a watched cluster will not alert.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Silence {
    /// Its own choice, or the default it follows.
    Off {
        own: bool,
    },
    SignIn,
    Paused,
    Starting,
    Unavailable,
}

impl Silence {
    /// Why nothing reads a cluster in `coverage` at `phase` now, if so: the states Home counts as
    /// sign-in needed, starting and unavailable.
    fn unread(coverage: &Coverage, phase: ReadPhase) -> Option<Self> {
        match coverage {
            Coverage::NeedsSignIn { .. } => Some(Self::SignIn),
            Coverage::Paused { .. } => Some(Self::Paused),
            Coverage::Failed(_) | Coverage::Unreachable { .. } | Coverage::WaitingTurn => {
                Some(Self::Unavailable)
            }
            Coverage::Watching { .. } | Coverage::Reconnecting { .. } => match phase {
                ReadPhase::Current => None,
                ReadPhase::Starting => Some(Self::Starting),
                ReadPhase::TimedOut | ReadPhase::Unavailable => Some(Self::Unavailable),
            },
            Coverage::Connecting { .. } if phase.warning() => Some(Self::Unavailable),
            Coverage::Connecting { .. }
            | Coverage::NotWatched
            | Coverage::Idle
            | Coverage::OffThisSession => Some(Self::Starting),
        }
    }

    pub(super) fn text(self) -> &'static str {
        match self {
            Self::Off { own: true } => "alerts off by its own setting",
            Self::Off { own: false } => "alerts off by default",
            Self::SignIn => "sign-in needed",
            Self::Paused => "paused: a kubeconfig file defining it can't be read",
            Self::Starting => "starting: not checked yet",
            Self::Unavailable => "unavailable: it can't be checked now",
        }
    }

    /// Whether Settings changes it. Home has the sign-in and the connection.
    pub(super) fn fixed_in_settings(self) -> bool {
        matches!(self, Self::Off { .. })
    }
}

/// A watched cluster that will not alert.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Silent {
    pub cluster: String,
    pub shown: String,
    pub why: Silence,
}

/// What Settings > Alerts says of the watched clusters.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Report {
    pub watched: usize,
    pub silent: Vec<Silent>,
    /// What stops every alert, whatever a cluster's own state.
    pub blocked: Option<&'static str>,
}

impl Report {
    pub(super) fn of(model: &ClustersModel, blocked: Option<&'static str>) -> Self {
        let reach = Reach::of(model);
        let silent = (reach.watched.iter())
            .filter_map(|item| {
                let cluster = (model.clusters.iter()).find(|c| c.info.name == item.cluster)?;
                let why = if item.on {
                    let status = model.sidebar_status(cluster);
                    Silence::unread(&status.coverage, status.phase)?
                } else {
                    Silence::Off {
                        own: off_by_choice(&model.settings, cluster),
                    }
                };
                Some(Silent {
                    cluster: item.cluster.clone(),
                    shown: item.shown.clone(),
                    why,
                })
            })
            .collect();
        Self {
            watched: reach.watched.len(),
            silent,
            blocked,
        }
    }

    /// The app's report, by the settings saved. `None` in a window without a running center, and
    /// while `settings.toml` cannot be read, which the section says itself.
    pub(super) fn from_app(cx: &App) -> Option<Self> {
        let center = cx.try_global::<Alerts>()?.0.read(cx);
        let model = center.model().read(cx);
        (model.settings_error.is_none()).then(|| Self::of(model, center.blocked()))
    }

    pub(super) fn text(&self) -> String {
        let noun = if self.watched == 1 {
            "cluster"
        } else {
            "clusters"
        };
        match (self.watched, self.blocked) {
            (0, _) => "No cluster is watched, so none will alert.".to_owned(),
            (all, Some(why)) => format!("0 of {all} watched {noun} will alert: {why}."),
            (all, None) => format!(
                "{} of {all} watched {noun} will alert.",
                all - self.silent.len()
            ),
        }
    }
}

#[cfg(test)]
#[path = "alert_reach_tests.rs"]
mod tests;
