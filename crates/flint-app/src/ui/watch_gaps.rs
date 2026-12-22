//! Watching that stopped without anyone choosing it (#1394): what each screen says it with.
//!
//! - `settings.toml` can't be read, so no saved watch and no alert is in force (#1396).
//! - A saved watch whose context kubeconfig no longer lists (#1397).
//! - The selected cluster that left kubeconfig, until dismissed (#1398).
//!
//! All of it only says what is missing. Nothing here connects a cluster, reads one or puts a
//! saved watch back in force.

// module-tests: watch_gaps_tests.rs

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use flint_core::ClusterId;
use flint_core::handle::ClusterSummary;
use flint_core::keep_watching::{KeepWatching, MAX_WATCHED_CLUSTERS};
use flint_core::problem_objects::SeverityCounts;
use jiff::Timestamp;

use super::clusters::ClustersModel;

/// What an invalid `settings.toml` stops, in the words every screen uses.
pub(super) const SETTINGS_INVALID: &str = "settings.toml is invalid. Until it is fixed, \
    background watching and alerts are stopped, nothing is trusted, and clusters on this machine \
    are protected too.";

/// The heading once the file is fixed but only a restart applies it.
pub(super) const RESTART_NEEDED: &str = "Restart Flint to apply settings.toml";

/// What holds until that restart.
pub(super) const UNTIL_RESTART: &str = "Until then background watching and alerts are stopped, \
    nothing is trusted, clusters on this machine are protected too, and clusters without a \
    proxy-url of their own do not connect.";

/// What Home says of a watched cluster kubeconfig no longer lists, in place of its state.
const NOT_IN_KUBECONFIG: &str = "not in kubeconfig";

/// The same while a kubeconfig file that may define it can't be read.
const NOT_LISTED: &str = "not listed";

/// A context that left kubeconfig while Flint ran, as it was then.
#[derive(Debug, Clone)]
struct Departed {
    at: Timestamp,
    summary: ClusterSummary,
    counts: Option<SeverityCounts>,
}

/// What the model remembers to say what stopped.
#[derive(Debug, Default)]
pub(super) struct WatchGaps {
    departed: HashMap<ClusterId, Departed>,
    /// The core reported settings at least once.
    settings_seen: bool,
    /// How many watches were saved when `settings.toml` stopped being readable. `None` while it
    /// reads, or when it never did in this run: then nobody knows.
    watched_before: Option<usize>,
    /// The selected cluster that left kubeconfig, until dismissed or back.
    removed_active: Option<ClusterId>,
    /// The unread kubeconfig files whose notice was dismissed.
    dismissed: Option<Vec<UnreadFile>>,
}

/// A kubeconfig file whose clusters are not listed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct UnreadFile {
    pub path: PathBuf,
    /// Why, unredacted; `None`: there is no such file.
    pub error: Option<String>,
}

/// A saved watch whose context is not listed.
#[derive(Debug, Clone)]
pub(super) struct MissingWatch {
    pub cluster: ClusterId,
    /// Its API server: as last listed, or as Keep Watching was turned on for it. The latter may
    /// name a proxy too, so it is matched and never shown.
    pub server: String,
    /// When it left, if that was in this run.
    pub since: Option<Timestamp>,
    /// A kubeconfig file can't be read and may still define it, so it is not known to be gone.
    pub unreadable: bool,
    /// The slot it had, if it left in this run.
    pub last: Option<ClusterSummary>,
    counts: Option<SeverityCounts>,
}

impl MissingWatch {
    /// Its state in a word or two.
    pub fn word(&self) -> &'static str {
        if self.unreadable {
            NOT_LISTED
        } else {
            NOT_IN_KUBECONFIG
        }
    }

    /// Why nothing watches it, with what was last known of it.
    pub fn note(&self, now: Timestamp, zone: &jiff::tz::TimeZone) -> String {
        if self.unreadable {
            return "Not listed: a kubeconfig file that may define it can't be read.".to_owned();
        }
        let mut note = match self.since {
            Some(at) => format!(
                "Not in kubeconfig since {}.",
                super::alert_center::inbox::short_time(at, now, zone)
            ),
            None => "Not in kubeconfig.".to_owned(),
        };
        if let Some(counts) = self.counts {
            note.push_str(&format!(" Last known: {}.", counts_text(counts)));
        }
        note
    }
}

/// "at least 2 critical, 1 warning", or "no problems".
fn counts_text(counts: SeverityCounts) -> String {
    let mut parts = Vec::new();
    if counts.critical > 0 {
        parts.push(format!("{} critical", counts.critical));
    }
    match counts.warning {
        0 => {}
        1 => parts.push("1 warning".to_owned()),
        n => parts.push(format!("{n} warnings")),
    }
    match (parts.is_empty(), counts.incomplete) {
        (true, true) => "no problems, partly checked".to_owned(),
        (true, false) => "no problems".to_owned(),
        (false, true) => format!("at least {}", parts.join(", ")),
        (false, false) => parts.join(", "),
    }
}

/// How the settings problem reads on every screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SettingsProblem {
    Invalid,
    RestartNeeded,
}

impl SettingsProblem {
    /// What Home says first.
    pub fn paused(self) -> &'static str {
        match self {
            Self::Invalid => "Watching and alerts are paused: settings.toml is invalid",
            Self::RestartNeeded => {
                "Watching and alerts are paused: restart Flint to apply settings.toml"
            }
        }
    }

    /// The heading of the sidebar's card and of Settings' banner.
    pub fn heading(self) -> &'static str {
        match self {
            Self::Invalid => SETTINGS_INVALID,
            Self::RestartNeeded => RESTART_NEEDED,
        }
    }
}

impl WatchGaps {
    /// Before the model takes `next` as its clusters in place of `before`.
    pub fn clusters_changed(
        &mut self,
        before: &[ClusterSummary],
        next: &[ClusterSummary],
        counts: impl Fn(&str) -> Option<SeverityCounts>,
        now: Timestamp,
    ) {
        let listed: HashSet<&str> = next.iter().map(|c| c.info.name.as_str()).collect();
        self.departed.retain(|name, _| !listed.contains(&**name));
        for summary in before {
            let name = summary.info.name.as_str();
            if !listed.contains(name) {
                self.departed.insert(
                    summary.info.name.clone(),
                    Departed {
                        at: now,
                        summary: summary.clone(),
                        counts: counts(name),
                    },
                );
            }
        }
        if (self.removed_active.as_deref()).is_some_and(|name| listed.contains(name)) {
            self.removed_active = None;
        }
    }

    /// Before the model takes new settings: `watched` clusters were saved as kept watching, and
    /// the settings were readable if `was_readable`; now they are if `readable`.
    pub fn settings_changed(&mut self, watched: usize, was_readable: bool, readable: bool) {
        let seen = std::mem::replace(&mut self.settings_seen, true);
        if readable {
            self.watched_before = None;
        } else if was_readable && seen {
            self.watched_before = Some(watched);
        }
    }

    pub fn active_removed(&mut self, cluster: ClusterId) {
        self.removed_active = Some(cluster);
    }
}

impl ClustersModel {
    /// What is wrong with `settings.toml`, if it is not in force.
    pub(super) fn settings_problem(&self) -> Option<SettingsProblem> {
        self.settings_error.as_ref()?;
        Some(if self.settings_restart_needed {
            SettingsProblem::RestartNeeded
        } else {
            SettingsProblem::Invalid
        })
    }

    /// The saved watches in force whose context is not listed, in their saved order. None while
    /// `settings.toml` can't be read: no saved watch is in force then.
    pub(super) fn missing_watches(&self) -> Vec<MissingWatch> {
        if !self.loaded {
            return Vec::new();
        }
        let mut seen = HashSet::new();
        (self.settings.watched_clusters.iter())
            .filter(|entry| seen.insert(entry.context.as_str()))
            // Those past the cap are not watched when listed either.
            .take(MAX_WATCHED_CLUSTERS)
            .filter(|entry| !self.clusters.iter().any(|c| c.info.name == entry.context))
            .map(|entry| {
                let departed = self.gaps.departed.get(&entry.context);
                let last = departed.map(|departed| departed.summary.clone());
                MissingWatch {
                    cluster: entry.context.clone(),
                    server: (last.as_ref())
                        .and_then(|last| last.info.server.clone())
                        .unwrap_or_else(|| entry.server.clone()),
                    since: departed.map(|departed| departed.at),
                    // One that left was confirmed gone: the core keeps listing a context that an
                    // unreadable file defined.
                    unreadable: departed.is_none() && !self.kubeconfig_errors.is_empty(),
                    last,
                    counts: departed.and_then(|departed| departed.counts),
                }
            })
            .collect()
    }

    /// Whether the kubeconfig files were read and there is no cluster to show at all: none listed,
    /// and no saved watch missing.
    pub(super) fn nothing_listed(&self) -> bool {
        self.loaded && self.clusters.is_empty() && self.missing_watches().is_empty()
    }

    /// How many clusters are meant to be kept watching and are not until someone acts: they wait
    /// for a sign-in or its confirmation, left kubeconfig, or `settings.toml` stopped being
    /// readable while they were saved.
    pub(super) fn blocked_watches(&self) -> usize {
        let views = self.keep_watching_views();
        let waiting = (views.values())
            .filter(|view| {
                matches!(
                    view.status,
                    KeepWatching::SignInNeeded | KeepWatching::NeedsConfirming
                )
            })
            .count();
        waiting + self.missing_watches().len() + self.gaps.watched_before.unwrap_or(0)
    }

    /// Whether saved watches may be stopped by an unreadable `settings.toml`: some were, or it
    /// never read in this run, so nobody knows.
    pub(super) fn settings_stop_watches(&self) -> bool {
        self.settings_error.is_some() && self.gaps.watched_before != Some(0)
    }

    /// The cluster that was selected when it left kubeconfig, until dismissed or back.
    pub(super) fn removed_active(&self) -> Option<&str> {
        self.gaps.removed_active.as_deref()
    }

    pub(super) fn dismiss_removed_active(&mut self) {
        self.gaps.removed_active = None;
    }

    /// The kubeconfig files whose clusters are not listed: unreadable, then missing ones. None
    /// while no cluster is listed at all: the main area then says where Flint looked.
    pub(super) fn unread_files(&self) -> Vec<UnreadFile> {
        if !self.loaded || self.nothing_listed() {
            return Vec::new();
        }
        let unreadable = (self.kubeconfig_errors.iter()).map(|(path, error)| UnreadFile {
            path: path.clone(),
            error: Some(error.clone()),
        });
        let missing = (self.kubeconfig_paths.iter())
            .filter(|(path, exists)| {
                !exists
                    && !self
                        .kubeconfig_errors
                        .iter()
                        .any(|(failed, _)| failed == path)
            })
            .map(|(path, _)| UnreadFile {
                path: path.clone(),
                error: None,
            });
        unreadable.chain(missing).collect()
    }

    /// [`Self::unread_files`], unless their notice was dismissed as they are now.
    pub(super) fn unread_files_to_show(&self) -> Vec<UnreadFile> {
        let files = self.unread_files();
        if self.gaps.dismissed.as_ref() == Some(&files) {
            Vec::new()
        } else {
            files
        }
    }

    /// Once every file reads, one that breaks again later is news.
    pub(super) fn forget_dismissal_once_read(&mut self) {
        if self.unread_files().is_empty() {
            self.gaps.dismissed = None;
        }
    }

    pub(super) fn dismiss_unread_files(&mut self) {
        self.gaps.dismissed = Some(self.unread_files());
    }
}

#[cfg(test)]
#[path = "watch_gaps_tests.rs"]
mod tests;
