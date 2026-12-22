//! Which watched clusters will alert, and why the others will not (#1395): one answer for the
//! header's Alerts button, Home, the sidebar and Settings > Alerts.
//!
//! The watched clusters are those Home calls watched ([`super::home::plan`]): kept watching, or read as
//! the selected cluster or an open set's member. [`Alerting`] is the only place that decides
//! whether one alerts: by its own choice, else the global one, and only while something reads it and
//! the system shows what Flint posts. Nothing posts while `settings.toml` cannot be read.

// module-tests: alert_reach_tests.rs

use flint_core::handle::ClusterSummary;
use flint_core::keep_watching::KeepWatching;
use gpui_kit::App;

use super::alert_center::{Alerts, Reading, read_now};
use super::clusters::{ClustersModel, Coverage};
use super::dashboard::cluster_card::ReadPhase;

/// Whether alerts are on for clusters without a choice of their own.
pub(super) fn global_on(model: &ClustersModel) -> bool {
    model.settings_error.is_none()
        && model
            .settings
            .global_alerts_while(model.any_kept_watching())
            .is_on()
}

/// Whether `cluster` is watched, as Home counts it.
fn watched(model: &ClustersModel, cluster: &ClusterSummary, coverage: &Coverage) -> bool {
    coverage.watching()
        || (model.keep_watching(&cluster.info.name))
            .is_some_and(|view| view.status != KeepWatching::Off)
}

/// Whether a new problem on a cluster posts a notification now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Alerting {
    /// Nothing looks for its problems.
    NotWatched,
    /// `settings.toml` is not in force, so nothing says whether to alert, and nothing alerts.
    Paused,
    /// Its own choice, or the default it follows.
    Off {
        own: bool,
    },
    /// Its setting is on, and it will not work now.
    But(Silence),
    On,
}

/// Why alerts that are on will not work now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Silence {
    SignIn,
    Paused,
    Starting,
    Unavailable,
    /// It is kept watching on another server or proxy than its context has now.
    Moved,
    /// Its context is not listed, in the words Home uses.
    Missing(&'static str),
    /// What keeps every alert from being shown ([`ClustersModel::alerts_blocked`]).
    Blocked(&'static str),
}

/// Whether a pass finds that `cluster` was watched on another server ([`Reading::Moved`]).
fn moved(model: &ClustersModel, cluster: &ClusterSummary) -> Option<Silence> {
    let moved = read_now(model, cluster, |now| matches!(now.reading, Reading::Moved));
    moved.then_some(Silence::Moved)
}

/// Why the alert engine would check nothing of `cluster`, if so: it is asked the same as a pass
/// asks ([`read_now`]), so what is said here is what alerts do.
fn unchecked(model: &ClustersModel, cluster: &ClusterSummary) -> Option<Silence> {
    let (checks, on_slot) = read_now(model, cluster, |now| {
        let on_slot = matches!(now.reading, Reading::Feed { .. });
        (now.reading.checks_anything(), on_slot)
    });
    let discovered = (model.discovery.get(&cluster.info.name))
        .is_some_and(|found| found.generation == cluster.generation);
    if checks {
        None
    } else if on_slot && !discovered {
        // Its API is still being read for the first time.
        Some(Silence::Starting)
    } else {
        Some(Silence::Unavailable)
    }
}

impl Silence {
    /// Why nothing reads a cluster in `coverage` at `phase` now, if so: the states Home counts as
    /// sign-in needed, starting and unavailable.
    fn unread(coverage: &Coverage, phase: ReadPhase) -> Option<Self> {
        match coverage {
            Coverage::NeedsSignIn { .. } => Some(Self::SignIn),
            Coverage::Paused { .. } => Some(Self::Paused),
            // None of a reconnecting cluster's watches is current.
            Coverage::Failed(_)
            | Coverage::Unreachable { .. }
            | Coverage::WaitingTurn
            | Coverage::Reconnecting { .. } => Some(Self::Unavailable),
            Coverage::Watching { .. } => match phase {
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
            Self::SignIn => "sign-in needed",
            Self::Paused => "watching is paused",
            Self::Starting => "still starting",
            Self::Unavailable => "it can't be checked now",
            Self::Moved => "its server or proxy changed",
            Self::Missing(why) | Self::Blocked(why) => why,
        }
    }
}

impl Alerting {
    pub(super) fn of(model: &ClustersModel, cluster: &ClusterSummary) -> Self {
        let coverage = model.coverage(cluster);
        if !watched(model, cluster, &coverage) {
            return Self::NotWatched;
        }
        let phase = model.phase_of(cluster, &coverage);
        Self::at(model, cluster, &coverage, phase)
    }

    /// [`Self::of`] the cluster called `cluster`.
    pub(super) fn named(model: &ClustersModel, cluster: &str) -> Self {
        (model.clusters.iter())
            .find(|c| c.info.name == cluster)
            .map_or(Self::NotWatched, |cluster| Self::of(model, cluster))
    }

    /// [`Self::of`], with its state and read phase already known.
    pub(super) fn at(
        model: &ClustersModel,
        cluster: &ClusterSummary,
        coverage: &Coverage,
        phase: ReadPhase,
    ) -> Self {
        if !watched(model, cluster, coverage) {
            return Self::NotWatched;
        }
        let server = cluster.info.server.as_deref();
        if let Some(silent) = Self::by_settings(model, &cluster.info.name, server) {
            return silent;
        }
        moved(model, cluster)
            .or_else(|| Silence::unread(coverage, phase))
            .or_else(|| unchecked(model, cluster))
            .or(model.alerts_blocked.map(Silence::Blocked))
            .map_or(Self::On, Self::But)
    }

    /// What the settings alone make of the context `cluster` on `server`: `None` while they have
    /// its alerts on.
    fn by_settings(model: &ClustersModel, cluster: &str, server: Option<&str>) -> Option<Self> {
        if model.settings_error.is_some() {
            return Some(Self::Paused);
        }
        let settings = &model.settings;
        let on = settings.alerts_on_while(cluster, server, model.any_kept_watching());
        let own = settings.cluster_alerts_choice(cluster, server) == Some(false);
        (!on).then_some(Self::Off { own })
    }

    /// Whether its setting is on, working now or not.
    pub(super) fn wanted(self) -> bool {
        matches!(self, Self::On | Self::But(_))
    }

    /// `on`, `on, but …`, `off` or that it is not watched. Never plain `on` while it will not work.
    pub(super) fn words(self) -> String {
        match self {
            Self::On => "on".to_owned(),
            Self::But(why) => format!("on, but {}", why.text()),
            Self::Off { .. } => "off".to_owned(),
            Self::NotWatched => "off: not watched".to_owned(),
            Self::Paused => "paused".to_owned(),
        }
    }

    /// Why it will not alert, for the list in Settings.
    pub(super) fn reason(self) -> &'static str {
        match self {
            Self::On => "",
            Self::But(why) => why.text(),
            Self::Off { own: true } => "alerts off by its own setting",
            Self::Off { own: false } => "alerts off by default",
            Self::NotWatched => "not watched",
            Self::Paused => "paused",
        }
    }

    /// Whether Settings changes it. Home has the sign-in and the connection.
    pub(super) fn fixed_in_settings(self) -> bool {
        matches!(self, Self::Off { .. })
    }

    /// Whether the sidebar marks the row of `cluster`: off by its own choice while alerts are on
    /// in general.
    pub(super) fn marked(self, model: &ClustersModel) -> bool {
        self == Self::Off { own: true } && global_on(model)
    }
}

/// The header's words for several clusters in `states`, called `noun` together.
pub(super) fn several(
    states: &[Alerting],
    global: bool,
    blocked: Option<&'static str>,
    noun: &str,
) -> String {
    let on = states.iter().filter(|s| **s == Alerting::On).count();
    let wanted = states.iter().any(|s| s.wanted());
    match (states.len(), blocked) {
        _ if !wanted && !global => "Alerts: off".to_owned(),
        (_, Some(why)) if wanted => format!("Alerts: on, but {why}"),
        (all, _) if on == all => "Alerts: on".to_owned(),
        (all, _) => format!("Alerts on for {on} of {all} {noun}"),
    }
}

/// A watched cluster and whether it alerts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct WatchedCluster {
    pub cluster: String,
    /// Its name as shown.
    pub shown: String,
    pub state: Alerting,
}

/// Whether each watched cluster alerts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Reach {
    /// Alerts are on for clusters without a choice of their own.
    pub global: bool,
    /// What stops every alert, whatever a cluster's own state.
    pub blocked: Option<&'static str>,
    /// In sidebar order.
    pub watched: Vec<WatchedCluster>,
}

impl Reach {
    pub(super) fn of(model: &ClustersModel) -> Self {
        Self::among(model, model.clusters.iter())
    }

    /// [`Self::of`], with the watched clusters already known.
    pub(super) fn over<'a>(
        model: &ClustersModel,
        watched: impl IntoIterator<Item = &'a str>,
    ) -> Self {
        let find = |id: &str| model.clusters.iter().find(|c| c.info.name == id);
        Self::among(model, watched.into_iter().filter_map(find))
    }

    fn among<'a>(
        model: &ClustersModel,
        clusters: impl Iterator<Item = &'a ClusterSummary>,
    ) -> Self {
        let names = model.names();
        // As Home shows them, after the listed ones.
        let missing = model.missing_watches();
        let missing = missing.iter().map(|missing| WatchedCluster {
            cluster: missing.cluster.clone(),
            shown: names.exact(&missing.cluster),
            state: Alerting::by_settings(model, &missing.cluster, Some(&missing.server))
                .unwrap_or(Alerting::But(Silence::Missing(missing.word()))),
        });
        let watched = clusters
            .map(|cluster| (cluster, Alerting::of(model, cluster)))
            .filter(|(_, state)| *state != Alerting::NotWatched)
            .map(|(cluster, state)| WatchedCluster {
                cluster: cluster.info.name.clone(),
                shown: names.exact(&cluster.info.name),
                state,
            })
            .chain(missing)
            .collect();
        Self {
            global: global_on(model),
            blocked: model.alerts_blocked,
            watched,
        }
    }

    /// The watched clusters that will not alert for a reason of their own, named only while
    /// others would lead one to expect them: with alerts off everywhere the header says it.
    pub(super) fn exceptions(&self) -> impl Iterator<Item = &WatchedCluster> {
        let expected = self.global || self.watched.iter().any(|c| c.state.wanted());
        (self.watched.iter()).filter(move |cluster| expected && has_own_reason(cluster.state))
    }

    /// Whether `cluster`'s setting is off while others' are on.
    pub(super) fn is_muted(&self, cluster: &str) -> bool {
        self.exceptions()
            .any(|c| c.cluster == cluster && matches!(c.state, Alerting::Off { .. }))
    }

    /// The header's words on a page about every cluster.
    pub(super) fn header(&self) -> String {
        let states: Vec<Alerting> = self.watched.iter().map(|c| c.state).collect();
        if self.global && states.is_empty() {
            return "Alerts: on, but no cluster is watched".to_owned();
        }
        several(&states, self.global, self.blocked, "watched")
    }

    /// What Settings > Alerts says of them.
    pub(super) fn report(&self) -> String {
        let all = self.watched.len();
        let noun = if all == 1 { "cluster" } else { "clusters" };
        let on = (self.watched.iter())
            .filter(|c| c.state == Alerting::On)
            .count();
        match self.blocked {
            _ if all == 0 => "No cluster is watched, so none will alert.".to_owned(),
            Some(why) => format!("0 of {all} watched {noun} will alert: {why}."),
            None => format!("{on} of {all} watched {noun} will alert."),
        }
    }

    /// The watched clusters Settings names, each with its own reason not to alert.
    pub(super) fn silent(&self) -> impl Iterator<Item = &WatchedCluster> {
        (self.watched.iter()).filter(|cluster| has_own_reason(cluster.state))
    }

    /// The app's, by the settings saved. `None` in a window without a running center, and while
    /// `settings.toml` cannot be read, which the section says itself.
    pub(super) fn from_app(cx: &App) -> Option<Self> {
        let center = cx.try_global::<Alerts>()?.0.read(cx);
        let model = center.model().read(cx);
        (model.settings_error.is_none()).then(|| Self::of(model))
    }
}

/// Whether `state` keeps a cluster from alerting for a reason that is its own, not every one's.
fn has_own_reason(state: Alerting) -> bool {
    !matches!(state, Alerting::On | Alerting::But(Silence::Blocked(_)))
}

#[cfg(test)]
#[path = "alert_reach_tests.rs"]
mod tests;
