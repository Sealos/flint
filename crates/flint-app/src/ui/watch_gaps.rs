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
use std::path::{Path, PathBuf};

use flint_core::ClusterId;
use flint_core::display::{file_name, single_line};
use flint_core::handle::ClusterSummary;
use flint_core::keep_watching::{KeepWatchView, KeepWatching, WatchedCluster};
use flint_core::problem_objects::SeverityCounts;
use flint_core::settings::server_identity;
use jiff::Timestamp;

use super::clusters::ClustersModel;

/// What an invalid `settings.toml` stops, in the words every screen uses.
pub(super) const SETTINGS_INVALID: &str = "settings.toml is invalid. Until it is fixed, \
    saved watches and alerts are paused, nothing is trusted, and clusters on this machine are \
    protected too.";

/// The heading once the file is fixed but only a restart applies it.
pub(super) const RESTART_NEEDED: &str = "Restart Flint to apply settings.toml";

/// What holds until that restart.
pub(super) const UNTIL_RESTART: &str = "Until then saved watches and alerts are paused, \
    nothing is trusted, clusters on this machine are protected too, and clusters without a \
    proxy-url of their own do not connect.";

/// What Home says of a watched cluster kubeconfig no longer lists, in place of its state.
const NOT_IN_KUBECONFIG: &str = "not in kubeconfig";

/// The same while a kubeconfig file that may define it can't be read.
const NOT_LISTED: &str = "not listed";

/// The most names a line lists before it counts the rest.
const NAMED: usize = 3;

/// "a, b, c and 2 more".
pub(super) fn named(names: &[String]) -> String {
    let shown = names.iter().take(NAMED).cloned().collect::<Vec<_>>();
    match names.len().saturating_sub(NAMED) {
        0 => shown.join(", "),
        more => format!("{} and {more} more", shown.join(", ")),
    }
}

/// A context that left kubeconfig while Flint ran, as it was then.
#[derive(Debug, Clone)]
struct Departed {
    at: Timestamp,
    summary: ClusterSummary,
    counts: Option<SeverityCounts>,
    /// [`choice_against_saved`] then.
    session: Option<bool>,
}

/// What the core goes by for a cluster instead of its saved watch: its choice for the session, or
/// that it was stopped though its entry could not be removed.
pub(super) fn choice_against_saved(view: &KeepWatchView) -> Option<bool> {
    let stopped = view.saved && view.status == KeepWatching::Off;
    view.session.or(stopped.then_some(false))
}

/// What the model remembers to say what stopped.
#[derive(Debug, Default)]
pub(super) struct WatchGaps {
    departed: HashMap<ClusterId, Departed>,
    /// The core reported settings at least once.
    settings_seen: bool,
    /// The saved watches in force when `settings.toml` stopped being readable. `None` while it
    /// reads, or when it never did in this run: then nobody knows.
    watched_before: Option<Vec<WatchedCluster>>,
    /// The selected cluster that left kubeconfig, until dismissed or back.
    removed_active: Option<ClusterId>,
    /// The unread kubeconfig files whose notice was dismissed, while they stay as they were.
    dismissed: Vec<UnreadFile>,
    /// Every kubeconfig file that existed at some time in this run.
    existed: HashSet<PathBuf>,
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
    /// Its API server: as last listed, or as Keep Watching was turned on for it.
    pub server: String,
    /// When it left, if that was in this run.
    pub since: Option<Timestamp>,
    /// The kubeconfig files that can't be read and may define it. While there is one, it is not
    /// known to be gone.
    pub unread: Vec<String>,
    /// It was watched for this session only: the core ended that with its context.
    pub session: bool,
    /// The slot it had, if it left in this run.
    pub last: Option<ClusterSummary>,
    counts: Option<SeverityCounts>,
}

impl Departed {
    /// This cluster as a missing watch. `server` is what its saved entry names, if it has one.
    fn missing(&self, server: &str, session: bool) -> MissingWatch {
        let last = self.summary.info.server.as_deref();
        MissingWatch {
            cluster: self.summary.info.name.clone(),
            server: last.unwrap_or(server).to_owned(),
            since: Some(self.at),
            unread: Vec::new(),
            session,
            last: Some(self.summary.clone()),
            counts: self.counts,
        }
    }
}

/// A kubeconfig file's name, on one line.
pub(super) fn shown_file(path: &Path) -> String {
    single_line(&file_name(path))
}

impl MissingWatch {
    pub fn unreadable(&self) -> bool {
        !self.unread.is_empty()
    }

    /// Its state in a word or two.
    pub fn word(&self) -> &'static str {
        if self.unreadable() {
            NOT_LISTED
        } else {
            NOT_IN_KUBECONFIG
        }
    }

    /// Why nothing watches it, with what was last known of it.
    pub fn note(&self, now: Timestamp, zone: &jiff::tz::TimeZone) -> String {
        if self.unreadable() {
            return format!(
                "Not listed: it may be defined in {}, which can't be read.",
                named(&self.unread)
            );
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
        if self.session {
            note.push_str(" Watched for this session only: turn it on again once it is back.");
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
            Self::Invalid => "Saved watches and alerts are paused: settings.toml is invalid",
            Self::RestartNeeded => {
                "Saved watches and alerts are paused: restart Flint to apply settings.toml"
            }
        }
    }

    /// Why something that needs the file can't be done, for a tooltip or a refusal.
    pub fn refusal(self) -> &'static str {
        match self {
            Self::Invalid => "settings.toml is invalid",
            Self::RestartNeeded => "settings.toml applies only after Flint restarts",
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
        known: impl Fn(&str) -> (Option<SeverityCounts>, Option<bool>),
        now: Timestamp,
    ) {
        let listed: HashSet<&str> = next.iter().map(|c| c.info.name.as_str()).collect();
        self.departed.retain(|name, _| !listed.contains(&**name));
        for summary in before {
            let name = summary.info.name.as_str();
            if !listed.contains(name) {
                let (counts, session) = known(name);
                self.departed.insert(
                    summary.info.name.clone(),
                    Departed {
                        at: now,
                        summary: summary.clone(),
                        counts,
                        session,
                    },
                );
            }
        }
        if (self.removed_active.as_deref()).is_some_and(|name| listed.contains(name)) {
            self.removed_active = None;
        }
    }

    /// Notes which kubeconfig files exist, of those looked for.
    pub fn files_seen(&mut self, paths: &[(PathBuf, bool)]) {
        let existing = paths.iter().filter(|(_, exists)| *exists);
        self.existed.extend(existing.map(|(path, _)| path.clone()));
    }

    /// Before the model takes new settings: `watched` are the saved watches in force so far, and
    /// the settings were readable if `was_readable`; now they are if `readable`.
    pub fn settings_changed(
        &mut self,
        watched: Vec<WatchedCluster>,
        was_readable: bool,
        readable: bool,
    ) {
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

    /// The saved watches in force, in their saved order: those the core watches, without the ones
    /// stopped.
    fn saved_in_force(&self) -> Vec<&WatchedCluster> {
        let settings = &self.settings;
        // The entry the core goes by, if it is among those that may run.
        let in_force = |entry: &&WatchedCluster| {
            (settings.watched_cluster(&entry.context)).is_some_and(|by| std::ptr::eq(by, *entry))
        };
        (settings.watched_clusters.iter())
            .filter(in_force)
            .filter(|entry| self.session_choice(&entry.context) != Some(false))
            .collect()
    }

    /// [`choice_against_saved`] of `cluster` now, or when it left kubeconfig.
    fn session_choice(&self, cluster: &str) -> Option<bool> {
        match self.keep_watching(cluster) {
            Some(view) => choice_against_saved(view),
            None => self.gaps.departed.get(cluster)?.session,
        }
    }

    /// The watches whose context is not listed: the saved ones in force, in their saved order, then
    /// those that were on for this session only. No saved one is in force while `settings.toml`
    /// can't be read.
    pub(super) fn missing_watches(&self) -> Vec<MissingWatch> {
        if !self.loaded {
            return Vec::new();
        }
        let saved = self.saved_in_force();
        let listed = |cluster: &str| self.is_listed(cluster);
        let mut missing: Vec<MissingWatch> = (saved.iter())
            .filter(|entry| !listed(&entry.context))
            .map(|entry| self.missing_watch(entry))
            .collect();
        let mut session: Vec<_> = (self.gaps.departed.values())
            .filter(|departed| departed.session == Some(true))
            .map(|departed| departed.missing("", true))
            .filter(|gone| !listed(&gone.cluster))
            .filter(|gone| !saved.iter().any(|entry| entry.context == gone.cluster))
            .collect();
        session.sort_by(|a, b| a.cluster.cmp(&b.cluster));
        missing.extend(session);
        missing
    }

    fn is_listed(&self, cluster: &str) -> bool {
        self.clusters.iter().any(|c| c.info.name == cluster)
    }

    /// The saved watch `entry`, whose context is not listed.
    fn missing_watch(&self, entry: &WatchedCluster) -> MissingWatch {
        let departed = self.gaps.departed.get(&entry.context);
        // What was last known is of the watched cluster only if the context still pointed at it.
        if let Some(departed) = departed
            && let Some(server) = departed.summary.info.server.as_deref()
            && server_identity(server) == server_identity(entry.api_server())
        {
            return departed.missing(entry.api_server(), false);
        }
        MissingWatch {
            cluster: entry.context.clone(),
            server: entry.api_server().to_owned(),
            since: departed.map(|departed| departed.at),
            // One that left in this run was confirmed gone: the core keeps listing a context that
            // an unreadable file defined.
            unread: match departed {
                Some(_) => Vec::new(),
                None => (self.kubeconfig_errors.iter())
                    .map(|(path, _)| shown_file(path))
                    .collect(),
            },
            session: false,
            last: None,
            counts: None,
        }
    }

    /// The saved watches not listed that were in force when `settings.toml` stopped being readable.
    /// Whether they still are is not known until it reads again.
    pub(super) fn held_watches(&self) -> Vec<MissingWatch> {
        if self.settings_error.is_none() {
            return Vec::new();
        }
        (self.gaps.watched_before.iter().flatten())
            .filter(|entry| !self.is_listed(&entry.context))
            .map(|entry| self.missing_watch(entry))
            .collect()
    }

    /// Forgets that `cluster` was watched for this session when it left kubeconfig.
    pub(super) fn forget_session_watch(&mut self, cluster: &str) {
        if let Some(departed) = self.gaps.departed.get_mut(cluster) {
            departed.session = None;
        }
    }

    /// Which clusters are still watched for this session while no saved watch is in force, if any.
    pub(super) fn still_watched_note(&self) -> Option<String> {
        self.settings_error.as_ref()?;
        let names = self.names();
        let views = self.keep_watching_views();
        let watched: Vec<String> = (views.iter())
            .filter(|(_, view)| view.session == Some(true) && view.status == KeepWatching::Watching)
            .map(|(cluster, _)| names.exact(cluster))
            .collect();
        (!watched.is_empty())
            .then(|| format!("Still watched for this session: {}.", named(&watched)))
    }

    /// Notes what the settings about to be replaced had in force.
    pub(super) fn note_settings(&mut self, readable: bool) {
        let watched = self.saved_in_force().into_iter().cloned().collect();
        let was_readable = self.settings_error.is_none();
        self.gaps.settings_changed(watched, was_readable, readable);
    }

    /// Whether the kubeconfig files were read and there is no cluster to show at all: none listed,
    /// and no saved watch missing.
    pub(super) fn nothing_listed(&self) -> bool {
        self.loaded && self.clusters.is_empty() && self.missing_watches().is_empty()
    }

    /// How many clusters are meant to be kept watching and are not: they wait for a sign-in or its
    /// confirmation, are not in kubeconfig, or were saved when `settings.toml` stopped being
    /// readable and have no choice for this session. Only what is known: with a file unreadable
    /// since launch, no saved watch is.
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
        waiting + self.missing_watches().len() + self.stopped_by_settings().unwrap_or(0)
    }

    /// How many saved watches an unreadable `settings.toml` stopped. `None` when that is not known:
    /// it never read in this run.
    pub(super) fn stopped_by_settings(&self) -> Option<usize> {
        if self.settings_error.is_none() {
            return Some(0);
        }
        let watched = self.gaps.watched_before.as_ref()?;
        let left = |entry: &&WatchedCluster| self.session_choice(&entry.context).is_none();
        Some(watched.iter().filter(left).count())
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
                    && !self.is_unused_default(path)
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

    /// [`Self::unread_files`] without those dismissed as they are now.
    pub(super) fn unread_files_to_show(&self) -> Vec<UnreadFile> {
        let mut files = self.unread_files();
        files.retain(|file| !self.gaps.dismissed.contains(file));
        files
    }

    /// A dismissed file that reads again, or fails in another way, is news the next time.
    pub(super) fn forget_changed_dismissals(&mut self) {
        let files = self.unread_files();
        self.gaps.dismissed.retain(|file| files.contains(file));
    }

    pub(super) fn dismiss_unread_files(&mut self) {
        self.gaps.dismissed = self.unread_files();
    }

    /// Whether `path` is the default kubeconfig file, looked for only because `KUBECONFIG` names
    /// none, and never was there in this run: many people have none.
    fn is_unused_default(&self, path: &Path) -> bool {
        self.kubeconfig_env
            .as_ref()
            .is_none_or(|env| env.is_empty())
            && !self.gaps.existed.contains(path)
            && std::env::home_dir().is_some_and(|home| path == home.join(".kube").join("config"))
    }
}

#[cfg(test)]
#[path = "watch_gaps_tests.rs"]
mod tests;
