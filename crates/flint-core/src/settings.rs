//! `settings.toml` and `state.toml` in Flint's config directory.
//!
//! The directory is `FLINT_CONFIG_DIR` if set, else the platform's config directory:
//! `~/Library/Application Support/Flint/` on macOS, and `$XDG_CONFIG_HOME/flint/` (by default
//! `~/.config/flint/`) on Linux. `state.toml` lives beside `settings.toml` on every platform, so
//! one directory (and one override) holds all of Flint's files. A missing file means defaults.
//! Flint never writes to kubeconfig files.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::cluster_sets::{self, ClusterSet};
use crate::thresholds::{self, ThresholdMetric, ThresholdSettings, Thresholds};

pub const SETTINGS_FILE: &str = "settings.toml";
pub const STATE_FILE: &str = "state.toml";
/// The expansion key for the navigation row holding empty API groups.
pub const EMPTY_GROUPS_KEY: &str = "#empty-groups";

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("could not read {path}: {source}")]
    Read { path: PathBuf, source: io::Error },
    #[error("could not parse {path}: {source}")]
    Parse {
        path: PathBuf,
        source: toml::de::Error,
    },
    #[error("could not write {path}: {source}")]
    Write { path: PathBuf, source: io::Error },
    #[error("could not serialize settings: {0}")]
    Serialize(#[from] toml::ser::Error),
    #[error("neither FLINT_CONFIG_DIR nor HOME is set")]
    NoConfigDir,
    /// The file parses but says something Flint will not guess at.
    #[error("invalid {path}: {reason}")]
    Invalid { path: PathBuf, reason: String },
    /// Turning local cluster protection off, confirmed over settings the file no longer holds
    /// (or with no confirmation at all).
    #[error("{PROTECTION_CONFIRMATION_STALE}")]
    ProtectionConfirmationStale,
    /// A proxy change reviewed over a `[proxy]` the file no longer holds.
    #[error("{PROXY_CHANGED_SINCE_REVIEW}")]
    ProxyChangedSinceReview,
}

/// Why turning local cluster protection off was refused: the confirmation was for other settings.
pub const PROTECTION_CONFIRMATION_STALE: &str =
    "settings.toml changed after turning off local cluster protection was confirmed; confirm again";

/// Why applying a proxy was refused: `settings.toml` holds another proxy than the one it was
/// reviewed over ([`crate::CoreHandle::apply_proxy`]).
pub const PROXY_CHANGED_SINCE_REVIEW: &str = "settings.toml changed: its proxy is not the one this change was reviewed over; review it again";

/// Which kinds are watched while a cluster is active (ADR-0008).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchMode {
    /// Watch every listable, watchable kind on the active cluster.
    #[default]
    All,
    /// Watch a kind only while a view for it is open. The telemetry feed that finds problems
    /// still runs while the cluster is connected as the selected cluster or a set member.
    OnView,
}

/// Light or dark, or following the system (`system`, the default). The app applies a change at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Appearance {
    /// Follow the system appearance (macOS, or the desktop's on Linux), live.
    #[default]
    System,
    Light,
    Dark,
}

/// Which keys the app listens to. The default keymap is the app's own; `terminal` adds the keys of
/// terminal Kubernetes navigators (`j` and `k` to move, `l` for logs) on top of it. Both run the
/// same registered actions, so a write action keeps its confirmation either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Keymap {
    /// The app's own keys only.
    #[default]
    Default,
    /// The terminal-style keys as well, outside text fields and shell tabs.
    Terminal,
}

/// A cluster as the user chose it: the context name and the API server URL it pointed to when
/// the user chose it. Both must match for the choice to hold, so a context that is re-pointed,
/// or has the same name in another `KUBECONFIG`, is not covered by it. Trust and session unlocks
/// (ADR-0015) pin a cluster this way.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ClusterPin {
    pub context: String,
    pub server: String,
}

impl ClusterPin {
    pub fn new(context: impl Into<String>, server: impl Into<String>) -> Self {
        Self {
            context: context.into(),
            server: server.into(),
        }
    }

    /// Whether this pin is `context` at `server` (a trailing slash aside).
    pub fn matches(&self, context: &str, server: &str) -> bool {
        self.context == context && same_server(&self.server, server)
    }
}

/// A cluster's colour tag (ADR-0014), from a fixed palette the theme gives a colour in light and
/// dark. Cosmetic: nothing that decides protection, trust or a write reads it.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ClusterTag {
    #[default]
    Blue,
    Purple,
    Teal,
    Green,
    Yellow,
    Red,
}

impl ClusterTag {
    /// The palette, in menu order.
    pub const ALL: [ClusterTag; 6] = [
        ClusterTag::Blue,
        ClusterTag::Purple,
        ClusterTag::Teal,
        ClusterTag::Green,
        ClusterTag::Yellow,
        ClusterTag::Red,
    ];

    /// Its name on screen and for assistive technology: colour is never the only signal.
    pub fn label(self) -> &'static str {
        match self {
            ClusterTag::Blue => "Blue",
            ClusterTag::Purple => "Purple",
            ClusterTag::Teal => "Teal",
            ClusterTag::Green => "Green",
            ClusterTag::Yellow => "Yellow",
            ClusterTag::Red => "Red",
        }
    }
}

/// A colour tag, for a context at one API server, compared as a [`ClusterPin`] is: a context
/// re-pointed elsewhere does not show it, and shows it again back at this server.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct TaggedCluster {
    pub context: String,
    pub server: String,
    pub tag: ClusterTag,
}

/// The global desktop alerts state, and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlobalAlerts {
    /// Chosen on.
    On,
    /// Never chosen, on because a cluster is kept watching.
    OnBecauseWatched,
    /// Chosen off, or never chosen with no cluster kept watching.
    Off,
}

impl GlobalAlerts {
    /// The state for an explicit `choice` (`None` when never chosen) and whether any cluster is
    /// kept watching. An explicit choice always wins.
    pub fn of(choice: Option<bool>, watching: bool) -> Self {
        match choice {
            Some(true) => Self::On,
            Some(false) => Self::Off,
            None if watching => Self::OnBecauseWatched,
            None => Self::Off,
        }
    }

    pub fn is_on(self) -> bool {
        self != Self::Off
    }

    /// What Settings > Alerts says.
    pub fn label(self) -> &'static str {
        match self {
            Self::On => "On",
            Self::OnBecauseWatched => "On (because clusters are watched)",
            Self::Off => "Off",
        }
    }
}

/// Whether a context at one API server posts desktop alerts, whatever the global setting. A
/// context re-pointed elsewhere follows the global setting, and this applies again back here.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ClusterAlerts {
    pub context: String,
    pub server: String,
    pub enabled: bool,
}

/// A cluster whose trouble starts a recording by itself (ADR-0018, #110): a context at the exact
/// API server it was turned on for, with its proxy if it has one
/// ([`crate::kubeconfig::ContextInfo::grant_server`]), pinned as keep watching pins it. Compared
/// exactly: a context re-pointed elsewhere, or reached through another proxy, is off.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct AutoRecordCluster {
    pub context: String,
    pub server: String,
}

/// One cluster the user trusts (ADR-0015): unlocked across restarts, pinned to its server.
pub type TrustedCluster = ClusterPin;

/// Whether a context is trusted, per [`Settings::trust`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrustState {
    NotTrusted,
    Trusted,
    /// The context name is trusted, but for a different API server URL. It counts as not
    /// trusted (so the cluster is protected) until the user trusts it again. `trusted_server` is
    /// the URL that was trusted.
    ServerChanged {
        trusted_server: String,
    },
}

impl TrustState {
    pub fn is_trusted(&self) -> bool {
        matches!(self, TrustState::Trusted)
    }
}

/// Where `context`, now at `server`, stands in a list of pins: `None` when the list does not
/// name it, `Some(Ok(()))` when a pin matches, `Some(Err(pinned))` when it names the context
/// only at another server (`pinned`). A context with no server never matches.
fn pin_state<'a>(
    pins: impl IntoIterator<Item = std::borrow::Cow<'a, ClusterPin>>,
    context: &str,
    server: Option<&str>,
) -> Option<Result<(), String>> {
    let mut changed = None;
    for pin in pins.into_iter().filter(|p| p.context == context) {
        if server.is_some_and(|s| pin.matches(context, s)) {
            return Some(Ok(()));
        }
        changed.get_or_insert_with(|| pin.server.clone());
    }
    changed.map(Err)
}

/// Lines a log session keeps by default ([`Settings::log_buffer_lines`]).
pub const DEFAULT_LOG_BUFFER_LINES: u32 = 100_000;

/// The shortest grace [`Settings::coverage_loss_after_seconds`] takes: a first full check at
/// launch or after a feed handover takes a few seconds, which must not raise an alert.
pub const MIN_COVERAGE_LOSS_AFTER_SECONDS: u32 = 60;
/// The range [`Settings::log_buffer_limit`] keeps the setting in, so a typo can neither make the
/// buffer useless nor let a chatty pod use gigabytes.
pub const LOG_BUFFER_LINES_RANGE: std::ops::RangeInclusive<u32> = 1_000..=1_000_000;

/// MiB of log lines a session keeps by default ([`Settings::log_buffer_mib`]).
pub const DEFAULT_LOG_BUFFER_MIB: u32 = 64;
/// The range [`Settings::log_buffer_bytes`] keeps the setting in, in MiB.
pub const LOG_BUFFER_MIB_RANGE: std::ops::RangeInclusive<u32> = 8..=1024;

/// MiB all log sessions together keep by default ([`Settings::log_total_mib`]).
pub const DEFAULT_LOG_TOTAL_MIB: u32 = 512;
/// The range [`Settings::log_total_bytes`] keeps the setting in, in MiB.
pub const LOG_TOTAL_MIB_RANGE: std::ops::RangeInclusive<u32> = 64..=16_384;

/// The text size, in pixels, Flint starts at and Actual Size returns to ([`Settings::text_size`]).
pub const DEFAULT_TEXT_SIZE: u32 = 15;
/// The range [`Settings::text_size_px`] keeps the setting in.
pub const TEXT_SIZE_RANGE: std::ops::RangeInclusive<u32> = 11..=22;

/// The range [`Settings::recording_retention`] keeps [`RecordingSettings::days`] in.
pub const RECORDING_DAYS_RANGE: std::ops::RangeInclusive<u32> = 1..=90;
/// The range [`Settings::recording_retention`] keeps [`RecordingSettings::recording_mb`] in.
pub const RECORDING_MB_RANGE: std::ops::RangeInclusive<u32> = 10..=10_000;
/// The range [`Settings::recording_retention`] keeps [`RecordingSettings::total_mb`] in.
pub const RECORDINGS_TOTAL_MB_RANGE: std::ops::RangeInclusive<u32> = 100..=100_000;

/// How long and how much recorded data is kept (`[recordings]`, ADR-0018). The oldest data goes
/// first; starred recordings are kept until deleted. Read at startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RecordingSettings {
    /// Days recorded data is kept.
    pub days: u32,
    /// Megabytes (10^6 bytes) one recording may take.
    pub recording_mb: u32,
    /// Megabytes all recordings together may take.
    pub total_mb: u32,
}

impl Default for RecordingSettings {
    fn default() -> Self {
        RecordingSettings {
            days: 7,
            recording_mb: 500,
            total_mb: 2000,
        }
    }
}

impl RecordingSettings {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// The proxy for cluster connections (`[proxy]`), for an app started from Finder or the Dock,
/// which does not get `HTTPS_PROXY` and `NO_PROXY` from a shell profile. A cluster entry's own
/// `proxy-url` still wins. Read at startup; a change made by hand applies after a restart, and one
/// saved from Settings at once ([`crate::CoreHandle::apply_proxy`]).
///
/// The URL can hold a password. Its `Debug` shows only the proxy's address, and
/// [`ProxySetting::shown_url`] is what may be displayed.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProxySetting {
    /// The proxy URL, `http://host:port`, `socks5://host:port` or `socks5h://host:port`, each
    /// with an optional `user:password@`. Set, it replaces
    /// `HTTPS_PROXY` and `NO_PROXY` from the environment.
    pub url: Option<String>,
    /// Servers reached without the proxy, as `NO_PROXY` lists them: host names, domains
    /// (`.example.com` or `*.example.com`), IP addresses and CIDR ranges, each with an optional
    /// `:port`, or `*` for all.
    pub no_proxy: Vec<String>,
}

impl ProxySetting {
    /// Whether nothing is set, so the environment decides alone.
    pub fn is_empty(&self) -> bool {
        self.url.as_deref().is_none_or(|u| u.trim().is_empty()) && self.no_proxy_list().is_none()
    }

    /// The URL as it may be shown and logged: scheme, host and port, never its credentials.
    pub fn shown_url(&self) -> Option<String> {
        let url = self.url.as_deref().filter(|u| !u.trim().is_empty())?;
        Some(crate::connection::proxy::shown(url))
    }

    /// The no-proxy list as `NO_PROXY` would hold it, or None if it names nothing.
    pub(crate) fn no_proxy_list(&self) -> Option<String> {
        let entries: Vec<&str> = self
            .no_proxy
            .iter()
            .map(|e| e.trim())
            .filter(|e| !e.is_empty())
            .collect();
        (!entries.is_empty()).then(|| entries.join(","))
    }

    /// This setting as `settings.toml` saves it: the URL and each no-proxy entry trimmed, and
    /// blank ones dropped.
    pub(crate) fn normalized(&self) -> Self {
        Self {
            url: self
                .url
                .as_deref()
                .map(str::trim)
                .filter(|u| !u.is_empty())
                .map(str::to_owned),
            no_proxy: self
                .no_proxy
                .iter()
                .map(|e| e.trim())
                .filter(|e| !e.is_empty())
                .map(str::to_owned)
                .collect(),
        }
    }

    /// Uses this setting for this process's cluster connections. The first call wins: contexts
    /// loaded under it are pinned to its route, so a later setting applies after a restart, or
    /// through [`crate::CoreHandle::apply_proxy`].
    pub fn use_for_this_process(&self) {
        crate::connection::proxy::use_setting(self);
    }

    /// Why Flint could not use this setting, if it could not: a URL it can't read or whose scheme
    /// it does not support, or a no-proxy entry that holds a comma or a space. What it says holds
    /// no credentials of the URL.
    pub fn check(&self) -> Result<(), String> {
        if let Some(url) = self.url.as_deref().map(str::trim).filter(|u| !u.is_empty()) {
            crate::connection::proxy::ProxyTarget::parse(url).map_err(|refused| match refused {
                crate::connection::proxy::ProxyRefused::Unsupported { shown, scheme } => {
                    format!(
                        "the proxy {shown} uses {scheme}, which Flint does not support; use \
                             an http://, socks5:// or socks5h:// proxy"
                    )
                }
                crate::connection::proxy::ProxyRefused::SocksCredentialTooLong => {
                    "the proxy's user name or password is longer than SOCKS5 allows (255 \
                         bytes)"
                        .to_owned()
                }
                _ => "the proxy URL can't be read; use http://, socks5:// or \
                          socks5h://host:port"
                    .to_owned(),
            })?;
        }
        for (n, entry) in self.no_proxy.iter().map(|e| e.trim()).enumerate() {
            if entry.contains(',') || entry.chars().any(char::is_whitespace) {
                // The entry itself is not quoted: a URL pasted into it may hold credentials.
                return Err(format!(
                    "no-proxy entry {} holds a comma or a space; give one host, domain, \
                     address or range per entry",
                    n + 1
                ));
            }
        }
        Ok(())
    }
}

impl std::fmt::Debug for ProxySetting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxySetting")
            .field("url", &self.shown_url())
            .field("no_proxy", &self.no_proxy)
            .finish()
    }
}

/// Replaces the `[proxy]` of `settings.toml` with `proxy`, or removes it when `proxy` sets
/// nothing, and writes the file. Returns the settings as written. The change was reviewed over
/// `expected`: if the file, as read for this write, holds another proxy (changed by hand or by
/// another Flint since), nothing is written and [`SettingsError::ProxyChangedSinceReview`] says
/// so. That check and the write hold a real file lock: where the folder supports none, nothing is
/// written. Only the core calls it, as it also puts the setting in use
/// ([`crate::CoreHandle::apply_proxy`]).
pub(crate) fn set_proxy(
    dir: &Path,
    proxy: &ProxySetting,
    expected: &ProxySetting,
) -> Result<Settings, SettingsError> {
    edit_settings_locked(dir, |table, path| {
        let held: ProxySetting = match table.get("proxy") {
            Some(value) => value
                .clone()
                .try_into()
                .map_err(|source| SettingsError::Parse {
                    path: path.to_owned(),
                    source,
                })?,
            None => ProxySetting::default(),
        };
        if held.normalized() != expected.normalized() {
            return Err(SettingsError::ProxyChangedSinceReview);
        }
        // Keys of the table this version does not know survive.
        let mut entry = match table.remove("proxy") {
            Some(toml::Value::Table(entry)) => entry,
            _ => toml::Table::new(),
        };
        entry.remove("url");
        entry.remove("no_proxy");
        if let Some(url) = proxy
            .url
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
        {
            entry.insert("url".into(), toml::Value::String(url.to_owned()));
        }
        let no_proxy: Vec<toml::Value> = proxy
            .no_proxy
            .iter()
            .map(|e| e.trim())
            .filter(|e| !e.is_empty())
            .map(|e| toml::Value::String(e.to_owned()))
            .collect();
        if !no_proxy.is_empty() {
            entry.insert("no_proxy".into(), toml::Value::Array(no_proxy));
        }
        if !entry.is_empty() {
            table.insert("proxy".into(), toml::Value::Table(entry));
        }
        Ok(true)
    })
}

/// User settings from `settings.toml`. Unknown keys are ignored so newer files still load.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Flint Light, Flint Dark, or whichever the system uses.
    pub appearance: Appearance,
    /// The keymap in use. The app's own (`default`) unless chosen in Settings.
    pub keymap: Keymap,
    /// The base text size in pixels, which every other text size follows (View > Bigger Text,
    /// Smaller Text, Actual Size). Read it through [`Settings::text_size_px`].
    pub text_size: u32,
    /// Clusters Flint may change without a session unlock (ADR-0015), as context name plus API
    /// server URL. Empty by default: every cluster but a known local one is protected.
    pub trusted_clusters: Vec<TrustedCluster>,
    /// Protect known local clusters too: contexts named as kind, minikube, Docker Desktop and
    /// OrbStack name them, with an API server on this machine. Off by default, so they start
    /// unlocked. Any other context is protected either way.
    pub protect_local_clusters: bool,
    /// Extra kubeconfig files, or folders of them, loaded after `KUBECONFIG` or `~/.kube/config`.
    /// `~` is expanded.
    pub kubeconfig_paths: Vec<PathBuf>,
    /// Overrides the `PATH` resolved from the login shell.
    pub path: Option<String>,
    /// Global watch mode.
    pub watch_mode: WatchMode,
    /// Per-cluster watch mode overrides, keyed by context name.
    pub cluster_watch_mode: BTreeMap<String, WatchMode>,
    /// Custom names shown for clusters, keyed by context name. Display only: kubeconfig is never
    /// written, and `FLINT_CLUSTER` and trust keep the context name. Read them
    /// through [`crate::display::ClusterNames`].
    pub cluster_names: BTreeMap<String, String>,
    /// Kubeconfig contexts pinned to the top of the sidebar.
    #[serde(
        deserialize_with = "readable_pins",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub pinned_clusters: Vec<String>,
    /// Colour tags, per context and server. Read them through [`Settings::cluster_tag`]. An entry
    /// this version cannot read counts as no tag, and stays in the file.
    #[serde(
        deserialize_with = "readable_cluster_tags",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub cluster_tags: Vec<TaggedCluster>,
    /// Named sets of 2 to 32 clusters (ADR-0014), each member pinned to context and server. An
    /// entry this version cannot use is left out, and stays in the file. Change them through
    /// [`crate::cluster_sets`].
    #[serde(
        deserialize_with = "crate::cluster_sets::readable_cluster_sets",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub cluster_sets: Vec<ClusterSet>,
    /// Dashboard warning thresholds (ADR-0017): global values and overrides per context and
    /// server. Read them through [`Settings::thresholds_for`]. A value this version cannot use
    /// falls back on its own and is logged when the file loads.
    #[serde(skip_serializing_if = "ThresholdSettings::is_empty")]
    pub thresholds: ThresholdSettings,
    /// Lines each log session keeps; older lines are dropped. Applies to sessions opened after
    /// a change. Read it through [`Settings::log_buffer_limit`].
    pub log_buffer_lines: u32,
    /// MiB of memory each log session's lines may take; the oldest lines are dropped when either
    /// this or `log_buffer_lines` is exceeded. Applies to sessions opened after a change. Read it
    /// through [`Settings::log_buffer_bytes`].
    pub log_buffer_mib: u32,
    /// MiB all log sessions together may keep. Over it, the tabs viewed least recently drop
    /// their oldest lines first (never the tab shown, beyond its own `log_buffer_mib`), and say
    /// so. Applies at once. Read it through [`Settings::log_total_bytes`].
    pub log_total_mib: u32,
    /// How long and how much recorded data is kept (`[recordings]`, ADR-0018). Read it through
    /// [`Settings::recording_retention`].
    #[serde(skip_serializing_if = "RecordingSettings::is_default")]
    pub recordings: RecordingSettings,
    /// Post a desktop notification when a watched cluster has a new problem (#210). Never
    /// chosen (the key is missing) follows whether a cluster is kept watching; an explicit
    /// `true` or `false` is always respected. Read it through [`Settings::global_alerts`].
    /// Covers only clusters with a telemetry feed, which watch mode On view never has.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub desktop_notifications: Option<bool>,
    /// Seconds without a full check before a kept cluster reports loss of coverage; 600 when
    /// left out. Values under [`MIN_COVERAGE_LOSS_AFTER_SECONDS`] count as that minimum, since
    /// launch and a feed handover leave a cluster briefly unchecked. Read it through
    /// [`Settings::coverage_loss_after`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coverage_loss_after_seconds: Option<u32>,
    /// Clusters kept watched in the background (ADR-0012), each bound to its server, with the
    /// background sign-in consent given for it, if any ([`crate::keep_watching::SavedSignIn`]).
    /// Change them through [`set_watched_cluster`] and [`set_watched_sign_in`].
    #[serde(
        deserialize_with = "crate::keep_watching::readable_watched",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub watched_clusters: Vec<crate::keep_watching::WatchedCluster>,
    /// Per-cluster choices that override `desktop_notifications`, per context and server. Read
    /// them through [`Settings::alerts_on`]. An entry this version cannot read counts as no
    /// choice, and stays in the file.
    #[serde(
        deserialize_with = "readable_cluster_alerts",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub cluster_alerts: Vec<ClusterAlerts>,
    /// Clusters whose CrashLoopBackOff, OOMKilled or failed Job starts a recording of the
    /// workload by itself (ADR-0018), while they are kept watching. Off for every cluster by
    /// default. Read them through [`Settings::auto_record`]; an entry this version cannot read
    /// counts as off, and stays in the file.
    #[serde(
        deserialize_with = "readable_auto_record",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub auto_record_clusters: Vec<AutoRecordCluster>,
    /// The proxy for cluster connections without a `proxy-url` of their own. Read at startup,
    /// and put in use again when Settings saves it.
    #[serde(skip_serializing_if = "ProxySetting::is_empty")]
    pub proxy: ProxySetting,
    /// The file these settings were read from or written as, down to keys this version ignores:
    /// not a setting, and left out of comparing settings ([`FileStamp`]).
    #[serde(skip)]
    pub file_stamp: FileStamp,
}

/// The exact contents of `settings.toml` that [`Settings`] were read from or written as, as a
/// digest. Built settings, and those read from no particular file, have no stamp, and match no
/// file. It is not a setting: settings compare equal whatever their stamps, and a stamp counts
/// only where [`FileStamp::same`] or [`SettingsRevision`] asks for it.
#[derive(Clone, Copy, Default)]
pub struct FileStamp(Stamp);

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Stamp {
    /// Not read from a file, or read from one no longer known.
    #[default]
    Unknown,
    /// No file: a first run.
    Missing,
    /// SHA-256 of the file's bytes.
    Sha256([u8; 32]),
}

impl FileStamp {
    /// The stamp of a file holding `text`, or of no file.
    fn of(text: Option<&str>) -> Self {
        FileStamp(match text {
            None => Stamp::Missing,
            Some(text) => {
                let digest = ring::digest::digest(&ring::digest::SHA256, text.as_bytes());
                let mut bytes = [0; 32];
                bytes.copy_from_slice(digest.as_ref());
                Stamp::Sha256(bytes)
            }
        })
    }

    /// Whether both stamp the same file contents, or neither stamps any.
    pub fn same(&self, other: &FileStamp) -> bool {
        self.0 == other.0
    }

    /// Whether `held`, a file just read, is the file this stamps. No stamp matches nothing.
    fn matches(&self, held: &FileStamp) -> bool {
        self.0 != Stamp::Unknown && self.0 == held.0
    }
}

/// Not a setting: see [`FileStamp`].
impl PartialEq for FileStamp {
    fn eq(&self, _: &FileStamp) -> bool {
        true
    }
}

impl Eq for FileStamp {}

impl std::fmt::Debug for FileStamp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self.0 {
            Stamp::Unknown => "FileStamp::Unknown",
            Stamp::Missing => "FileStamp::Missing",
            Stamp::Sha256(_) => "FileStamp::Sha256(..)",
        })
    }
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            appearance: Appearance::default(),
            keymap: Keymap::default(),
            text_size: DEFAULT_TEXT_SIZE,
            trusted_clusters: Vec::new(),
            protect_local_clusters: false,
            kubeconfig_paths: Vec::new(),
            path: None,
            watch_mode: WatchMode::default(),
            cluster_watch_mode: BTreeMap::new(),
            cluster_names: BTreeMap::new(),
            pinned_clusters: Vec::new(),
            cluster_tags: Vec::new(),
            cluster_sets: Vec::new(),
            thresholds: ThresholdSettings::default(),
            log_buffer_lines: DEFAULT_LOG_BUFFER_LINES,
            log_buffer_mib: DEFAULT_LOG_BUFFER_MIB,
            log_total_mib: DEFAULT_LOG_TOTAL_MIB,
            recordings: RecordingSettings::default(),
            desktop_notifications: None,
            coverage_loss_after_seconds: None,
            watched_clusters: Vec::new(),
            cluster_alerts: Vec::new(),
            auto_record_clusters: Vec::new(),
            proxy: ProxySetting::default(),
            file_stamp: FileStamp::default(),
        }
    }
}

impl Settings {
    /// The coverage-loss grace set, at least [`MIN_COVERAGE_LOSS_AFTER_SECONDS`]; `None` when
    /// unset, so the alert engine's default applies.
    pub fn coverage_loss_after(&self) -> Option<jiff::SignedDuration> {
        self.coverage_loss_after_seconds.map(|seconds| {
            jiff::SignedDuration::from_secs(i64::from(seconds.max(MIN_COVERAGE_LOSS_AFTER_SECONDS)))
        })
    }

    /// `context`'s keep-watching entry, if it is among those that may run.
    pub fn watched_cluster(&self, context: &str) -> Option<&crate::keep_watching::WatchedCluster> {
        self.watched_clusters
            .iter()
            .take(crate::keep_watching::MAX_WATCHED_CLUSTERS)
            .find(|entry| entry.context == context)
    }

    /// Whether trouble on `context` at `server` (its grant server, proxy included) starts a
    /// recording by itself. Off unless turned on for exactly that server.
    pub fn auto_record(&self, context: &str, server: Option<&str>) -> bool {
        server.is_some_and(|server| {
            self.auto_record_clusters
                .iter()
                .any(|e| e.context == context && e.server == server)
        })
    }

    /// [`Settings::recordings`] as the store applies it, each value kept within its range.
    pub fn recording_retention(&self) -> crate::recordings::Retention {
        let r = &self.recordings;
        let within = |value: u32, range: &std::ops::RangeInclusive<u32>| {
            u64::from(value.clamp(*range.start(), *range.end()))
        };
        let days = within(r.days, &RECORDING_DAYS_RANGE);
        crate::recordings::Retention {
            max_age: std::time::Duration::from_secs(days * 24 * 60 * 60),
            max_recording_bytes: within(r.recording_mb, &RECORDING_MB_RANGE) * 1000 * 1000,
            max_total_bytes: within(r.total_mb, &RECORDINGS_TOTAL_MB_RANGE) * 1000 * 1000,
        }
    }

    /// [`Settings::log_buffer_lines`], kept within [`LOG_BUFFER_LINES_RANGE`].
    pub fn log_buffer_limit(&self) -> usize {
        self.log_buffer_lines.clamp(
            *LOG_BUFFER_LINES_RANGE.start(),
            *LOG_BUFFER_LINES_RANGE.end(),
        ) as usize
    }

    /// [`Settings::text_size`] kept within [`TEXT_SIZE_RANGE`], so a hand-edited file can make
    /// the text neither unreadable nor too big to lay out.
    pub fn text_size_px(&self) -> u32 {
        clamp_text_size(self.text_size)
    }

    /// [`Settings::log_buffer_mib`] in bytes, kept within [`LOG_BUFFER_MIB_RANGE`].
    pub fn log_buffer_bytes(&self) -> usize {
        let mib = self
            .log_buffer_mib
            .clamp(*LOG_BUFFER_MIB_RANGE.start(), *LOG_BUFFER_MIB_RANGE.end());
        mib as usize * 1024 * 1024
    }

    /// [`Settings::log_total_mib`] in bytes, kept within [`LOG_TOTAL_MIB_RANGE`] and never
    /// below one session's own cap ([`Settings::log_buffer_bytes`]), so the tab shown never
    /// wipes every other one.
    pub fn log_total_bytes(&self) -> usize {
        let mib = self
            .log_total_mib
            .clamp(*LOG_TOTAL_MIB_RANGE.start(), *LOG_TOTAL_MIB_RANGE.end());
        (mib as usize * 1024 * 1024).max(self.log_buffer_bytes())
    }

    /// The watch mode for a cluster: its override if there is one, else the global mode.
    pub fn watch_mode_for(&self, cluster: &str) -> WatchMode {
        self.cluster_watch_mode
            .get(cluster)
            .copied()
            .unwrap_or(self.watch_mode)
    }

    /// Whether `context`, currently pointing at `server`, is trusted (ADR-0015). A context with
    /// no server (its cluster entry is missing) is never trusted.
    pub fn trust(&self, context: &str, server: Option<&str>) -> TrustState {
        let pins = self.trusted_clusters.iter().map(std::borrow::Cow::Borrowed);
        match pin_state(pins, context, server) {
            Some(Ok(())) => TrustState::Trusted,
            Some(Err(trusted_server)) => TrustState::ServerChanged { trusted_server },
            None => TrustState::NotTrusted,
        }
    }

    /// The colour tag of `context` at `server`. A context with no server has none.
    pub fn cluster_tag(&self, context: &str, server: Option<&str>) -> Option<ClusterTag> {
        let server = server?;
        self.cluster_tags
            .iter()
            .find(|e| e.context == context && same_server(&e.server, server))
            .map(|e| e.tag)
    }

    /// This cluster's own alert choice, if it has one at `server`.
    pub fn cluster_alerts_choice(&self, context: &str, server: Option<&str>) -> Option<bool> {
        let server = server?;
        self.cluster_alerts
            .iter()
            .find(|e| e.context == context && same_server(&e.server, server))
            .map(|e| e.enabled)
    }

    /// The global desktop alerts state by the saved watch entries alone. The running app uses
    /// [`Settings::global_alerts_while`] with the watches actually in effect, session-only ones
    /// included.
    pub fn global_alerts(&self) -> GlobalAlerts {
        self.global_alerts_while(!self.watched_clusters.is_empty())
    }

    /// The global desktop alerts state: the explicit choice, else on while a cluster is kept
    /// watching (`watching`).
    pub fn global_alerts_while(&self, watching: bool) -> GlobalAlerts {
        GlobalAlerts::of(self.desktop_notifications, watching)
    }

    /// Whether `context` at `server` posts desktop alerts by the saved watch entries alone.
    pub fn alerts_on(&self, context: &str, server: Option<&str>) -> bool {
        self.alerts_on_while(context, server, !self.watched_clusters.is_empty())
    }

    /// Whether `context` at `server` posts desktop alerts: its own choice, else the global one
    /// while a cluster is kept watching (`watching`).
    pub fn alerts_on_while(&self, context: &str, server: Option<&str>, watching: bool) -> bool {
        self.cluster_alerts_choice(context, server)
            .unwrap_or(self.global_alerts_while(watching).is_on())
    }

    /// The dashboard thresholds in force for `context` at `server`. A context with no server gets
    /// the global values.
    pub fn thresholds_for(&self, context: &str, server: Option<&str>) -> Thresholds {
        self.thresholds.for_cluster(context, server)
    }

    /// What applies while `settings.toml` cannot be read, keeping the harmless parts of `self`
    /// (the settings in force before, or the defaults): nothing is trusted, and known local clusters are protected too, since the file may have said
    /// `protect_local_clusters = true`. Every choice that opens something up is dropped until
    /// the file parses again.
    pub fn unreadable_fallback(self) -> Settings {
        Settings {
            trusted_clusters: Vec::new(),
            protect_local_clusters: true,
            watched_clusters: Vec::new(),
            // Reads clusters unasked: off until the file can be read again.
            auto_record_clusters: Vec::new(),
            // Settings not as the file holds them stand for no file.
            file_stamp: FileStamp::default(),
            ..self
        }
    }

    /// `kubeconfig_paths` with a leading `~` replaced by `home`.
    pub fn expanded_kubeconfig_paths(&self, home: Option<&Path>) -> Vec<PathBuf> {
        self.kubeconfig_paths
            .iter()
            .map(|p| expand_tilde(p, home))
            .collect()
    }
}

fn readable_pins<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<String>, D::Error> {
    let toml::Value::Array(entries) = toml::Value::deserialize(deserializer)? else {
        return Ok(Vec::new());
    };
    Ok(entries
        .into_iter()
        .filter_map(|entry| match entry {
            toml::Value::String(context) => Some(context),
            _ => None,
        })
        .collect())
}

/// The entries of `cluster_tags` this version can read. A tag is cosmetic, so an unknown colour
/// or a malformed entry is no tag, and never makes the settings file unreadable.
fn readable_cluster_tags<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<TaggedCluster>, D::Error> {
    let toml::Value::Array(entries) = toml::Value::deserialize(deserializer)? else {
        return Ok(Vec::new());
    };
    Ok(entries
        .into_iter()
        .filter_map(|entry| entry.try_into().ok())
        .collect())
}

/// The entries of `cluster_alerts` this version can read. A malformed entry is no choice, and
/// never makes the settings file unreadable.
fn readable_cluster_alerts<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<ClusterAlerts>, D::Error> {
    let toml::Value::Array(entries) = toml::Value::deserialize(deserializer)? else {
        return Ok(Vec::new());
    };
    Ok(entries
        .into_iter()
        .filter_map(|entry| entry.try_into().ok())
        .collect())
}

/// The entries of `auto_record_clusters` this version can read. A malformed entry is off, and
/// never makes the settings file unreadable.
fn readable_auto_record<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<AutoRecordCluster>, D::Error> {
    let toml::Value::Array(entries) = toml::Value::deserialize(deserializer)? else {
        return Ok(Vec::new());
    };
    Ok(entries
        .into_iter()
        .filter_map(|entry| entry.try_into().ok())
        .collect())
}

/// UI state from `state.toml`: what the window looked like, so the next start looks the same.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    /// Sidebar order of clusters (context names). Clusters not listed follow in kubeconfig order.
    pub cluster_order: Vec<String>,
    /// Clusters pinned to the top of the sidebar.
    pub pinned_clusters: BTreeSet<String>,
    /// The namespace filter last used per cluster (context name). Missing or empty means all
    /// namespaces.
    pub namespace_filters: BTreeMap<String, Vec<String>>,
    /// The kind last open per cluster (context name), as a kind id (`pods`,
    /// `deployments.apps`). Reopened when the cluster is selected again, after a restart too.
    pub last_views: BTreeMap<String, String>,
    /// Expanded navigation rows per cluster (context name), by section title or
    /// [`EMPTY_GROUPS_KEY`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub nav_more: BTreeMap<String, BTreeSet<String>>,
    /// Pane sizes and collapse state. Missing means the default layout.
    pub panes: PaneWidths,
    /// The sort chosen per cluster (context name) and kind id, by column key
    /// ([`crate::Column::key`]). Missing means the kind's default order.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub list_sorts: BTreeMap<String, BTreeMap<String, ListSort>>,
    /// Cluster context names whose Replica Sets list shows old revisions.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub show_old_revisions: BTreeSet<String>,
    /// The column widths of each list as last measured, per cluster (context name) and kind id,
    /// so a list opens at its final widths. Missing means measure from scratch.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub list_widths: ListWidths,
    /// The same for combined lists of a cluster set, per set key (the member context names,
    /// sorted, as a JSON array) and kind id.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub set_list_widths: ListWidths,
    /// Saved layout preference for the Home screen (`cards` or `compact`). Missing means auto
    /// (compact table above the default cluster-count threshold).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home_layout: Option<HomeLayout>,
    /// When the user last looked at Flint (RFC 3339 timestamp), for Home's "Since you last looked"
    /// summary (#1307). Missing before the window has ever lost focus or closed.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "option_timestamp"
    )]
    pub last_looked_at: Option<jiff::Timestamp>,
}

mod option_timestamp {
    use jiff::Timestamp;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(value: &Option<Timestamp>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match value {
            Some(ts) => serializer.serialize_str(&ts.to_string()),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<Timestamp>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let Some(text) = Option::<String>::deserialize(deserializer)? else {
            return Ok(None);
        };
        text.parse::<Timestamp>()
            .map(Some)
            .map_err(serde::de::Error::custom)
    }
}

/// How the Home screen lays out watched clusters (`state.toml`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HomeLayout {
    Cards,
    Compact,
}

/// Saved column widths by scope (a context name, or a set key) and then kind id.
pub type ListWidths = BTreeMap<String, BTreeMap<String, SavedColumnWidths>>;

/// A list's column widths as `state.toml` keeps them: characters per column key
/// ([`crate::Column::key`]).
pub type SavedColumnWidths = BTreeMap<String, u32>;

/// A list's sort as `state.toml` keeps it: the column's key ([`crate::Column::key`]), not its
/// header, and the direction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListSort {
    pub column: String,
    #[serde(default)]
    pub descending: bool,
}

/// The window's pane sizes in points and which side panes are collapsed (`[panes]` in
/// `state.toml`). The sizes are kept when panes are collapsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PaneWidths {
    pub clusters: Option<u32>,
    pub navigation: Option<u32>,
    pub detail: Option<u32>,
    /// The bottom dock's height (log and shell tabs).
    pub dock: Option<u32>,
    /// Show the cluster sidebar as a strip of status markers.
    pub clusters_collapsed: bool,
    /// Hide the navigation pane when a cluster or set is open.
    pub navigation_collapsed: bool,
}

/// Where an OS keeps per-user configuration, for [`config_dir_from`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfigLayout {
    /// `~/Library/Application Support/Flint`.
    MacOs,
    /// The XDG Base Directory layout: `$XDG_CONFIG_HOME/flint`, else `~/.config/flint`.
    Xdg,
}

impl ConfigLayout {
    const HOST: ConfigLayout = if cfg!(target_os = "macos") {
        ConfigLayout::MacOs
    } else {
        ConfigLayout::Xdg
    };
}

/// Flint's config directory: `FLINT_CONFIG_DIR`, else the platform default (see the module docs).
pub fn config_dir() -> Result<PathBuf, SettingsError> {
    config_dir_from(
        ConfigLayout::HOST,
        std::env::var_os("FLINT_CONFIG_DIR").map(PathBuf::from),
        std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
        std::env::home_dir(),
    )
}

/// The directory Flint uses on this OS when `FLINT_CONFIG_DIR` is not set, for the given
/// `XDG_CONFIG_HOME` (read on Linux only) and home directory.
pub fn default_config_dir(
    xdg_config_home: Option<PathBuf>,
    home: Option<PathBuf>,
) -> Result<PathBuf, SettingsError> {
    config_dir_from(ConfigLayout::HOST, None, xdg_config_home, home)
}

/// The config directory: `override_dir` if set and not empty, else `layout`'s default.
fn config_dir_from(
    layout: ConfigLayout,
    override_dir: Option<PathBuf>,
    xdg_config_home: Option<PathBuf>,
    home: Option<PathBuf>,
) -> Result<PathBuf, SettingsError> {
    if let Some(dir) = override_dir.filter(|d| !d.as_os_str().is_empty()) {
        return Ok(dir);
    }
    match layout {
        ConfigLayout::MacOs => home.map(|h| h.join("Library/Application Support/Flint")),
        // The XDG spec says a relative `XDG_CONFIG_HOME` is invalid and must be ignored.
        ConfigLayout::Xdg => match xdg_config_home.filter(|d| d.is_absolute()) {
            Some(dir) => Some(dir.join("flint")),
            None => home.map(|h| h.join(".config/flint")),
        },
    }
    .ok_or(SettingsError::NoConfigDir)
}

pub fn load_settings(dir: &Path) -> Result<Settings, SettingsError> {
    let path = dir.join(SETTINGS_FILE);
    let Some(text) = read_settings_text(&path)? else {
        return Ok(Settings {
            file_stamp: FileStamp::of(None),
            ..Settings::default()
        });
    };
    let (mut settings, table) = parse_settings(&text, &path)?;
    settings.file_stamp = FileStamp::of(Some(&text));
    // Unknown keys are ignored, so a newer file still loads; a misspelling of a known key
    // (`protect_local_cluster`) would then fail open without a word. Say so in the log.
    for (unknown, known) in misspelled_keys(&table) {
        tracing::warn!(
            "settings.toml: unknown key `{unknown}` is ignored; did you mean `{known}`?"
        );
    }
    if let Some(section) = table.get(thresholds::SECTION_KEY) {
        for issue in ThresholdSettings::from_toml(section).1 {
            tracing::warn!("settings.toml: {issue}");
        }
    }
    if let Some(sets) = table.get(cluster_sets::SECTION_KEY) {
        let ignored = cluster_sets::ignored_entries(sets);
        if ignored > 0 {
            tracing::warn!("settings.toml: ignoring {ignored} unusable cluster_sets entries");
        }
    }
    Ok(settings)
}

/// The top-level keys of [`Settings`].
const SETTINGS_KEYS: &[&str] = &[
    "appearance",
    "keymap",
    "text_size",
    "trusted_clusters",
    "protect_local_clusters",
    "kubeconfig_paths",
    "path",
    "watch_mode",
    "cluster_watch_mode",
    "cluster_names",
    "pinned_clusters",
    "cluster_tags",
    cluster_sets::SECTION_KEY,
    thresholds::SECTION_KEY,
    "log_buffer_lines",
    "log_buffer_mib",
    "log_total_mib",
    "recordings",
    "desktop_notifications",
    "coverage_loss_after_seconds",
    "cluster_alerts",
    "auto_record_clusters",
    "proxy",
];

/// The keys of `table` that are not settings but look like a misspelt one (at most two edits
/// away, or one with an `s` added or dropped), each with the key it resembles.
fn misspelled_keys(table: &toml::Table) -> Vec<(String, &'static str)> {
    table
        .keys()
        .filter(|k| !SETTINGS_KEYS.contains(&k.as_str()))
        .filter_map(|k| {
            SETTINGS_KEYS
                .iter()
                .find(|known| known.len() > 4 && edit_distance(k, known) <= 2)
                .map(|known| (k.clone(), *known))
        })
        .collect()
}

/// Levenshtein distance, by characters.
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cur = row[j + 1];
            row[j + 1] = (prev + usize::from(ca != *cb)).min(row[j] + 1).min(cur + 1);
            prev = cur;
        }
    }
    row[b.len()]
}

/// [`load_settings`], or, when the file cannot be read, the defaults made safe with
/// [`Settings::unreadable_fallback`] and why it could not be read. A missing file is the
/// defaults, with no error.
pub fn load_settings_or_fallback(dir: &Path) -> (Settings, Option<String>) {
    match load_settings(dir) {
        Ok(s) => (s, None),
        Err(e) => (
            Settings::default().unreadable_fallback(),
            Some(e.safe_reason()),
        ),
    }
}

impl SettingsError {
    /// One line on what is wrong, safe to log or show: it never quotes a value from
    /// the file. A parse error names the unknown field, if any, and the line and column, ahead
    /// of the path, so cutting a long path keeps them.
    pub fn safe_reason(&self) -> String {
        let SettingsError::Parse { path, source } = self else {
            return crate::redact::safe_error_summary(&self.to_string());
        };
        let what = unknown_field(source.message()).map_or_else(
            || "invalid TOML".to_owned(),
            |f| format!("unknown field {f}"),
        );
        let text = source.to_string();
        let at = text
            .lines()
            .next()
            .and_then(|line| line.strip_prefix("TOML parse error at "))
            .filter(|at| {
                at.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b" ,".contains(&b))
            });
        let reason = match at {
            Some(at) => format!("{what} at {at} in {}", path.display()),
            None => format!("{what} in {}", path.display()),
        };
        crate::redact::safe_error_summary(&reason)
    }
}

/// The key in serde's ``unknown field `key`, expected ...``, if it is a plain name that does not
/// look like a credential. A key is the one thing such a message quotes that is not a value.
fn unknown_field(message: &str) -> Option<&str> {
    let (field, rest) = message.strip_prefix("unknown field `")?.split_once('`')?;
    // A quoted key can hold a backtick: then this is not the whole key.
    if !(rest.is_empty() || rest.starts_with(',')) {
        return None;
    }
    let plain = (1..=64).contains(&field.len())
        && field
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));
    (plain && crate::redact::redact_credentials(field).count == 0).then_some(field)
}

pub fn load_state(dir: &Path) -> Result<State, SettingsError> {
    load_toml(&dir.join(STATE_FILE))
}

pub fn save_state(dir: &Path, state: &State) -> Result<(), SettingsError> {
    write_atomic(
        &dir.join(STATE_FILE),
        &toml::to_string_pretty(state)?,
        DanglingLink::Replace,
    )
}

/// `pin` with its server as [`server_identity`] gives it.
fn pin_identity(pin: &ClusterPin) -> ClusterPin {
    ClusterPin::new(pin.context.clone(), server_identity(&pin.server))
}

/// Server URLs compare equal when they differ only by a trailing slash.
fn same_server(a: &str, b: &str) -> bool {
    server_identity(a) == server_identity(b)
}

/// The endpoint a cluster pin compares: the API server URL as the kubeconfig has it, without a
/// trailing slash. It may hold credentials, so it is for comparing (and keying), never showing.
pub fn server_identity(server: &str) -> &str {
    server.trim_end_matches('/')
}

/// Trusts `context` at `server` (`Some`), or stops trusting it (`None`), and writes
/// `settings.toml`: trusting replaces any older entry
/// for the same context, and untrusting removes every entry for it. Returns the settings as
/// written.
pub fn set_trusted(
    dir: &Path,
    context: &str,
    server: Option<&str>,
) -> Result<Settings, SettingsError> {
    set_pin(dir, "trusted_clusters", context, server)
}

/// Pins `context` at `server` in the list of pins under `key` (`Some`, replacing the context's
/// older pins), or removes the context's pins (`None`), and writes `settings.toml`.
fn set_pin(
    dir: &Path,
    key: &str,
    context: &str,
    server: Option<&str>,
) -> Result<Settings, SettingsError> {
    edit_settings(dir, |table, path| {
        let mut current: Vec<ClusterPin> = match table.get(key) {
            Some(value) => value
                .clone()
                .try_into()
                .map_err(|source| SettingsError::Parse {
                    path: path.to_owned(),
                    source,
                })?,
            None => Vec::new(),
        };
        current.retain(|e| e.context != context);
        if let Some(server) = server {
            current.push(ClusterPin::new(context, server));
        }
        current.sort();
        table.insert(key.into(), toml::Value::try_from(&current)?);
        Ok(())
    })
}

/// Sets the global watch mode (`cluster` is `None`), or a cluster's override (`mode` `None`
/// removes it, so the cluster follows the global mode), and writes `settings.toml`. Returns the
/// settings as written.
pub fn set_watch_mode(
    dir: &Path,
    cluster: Option<&str>,
    mode: Option<WatchMode>,
) -> Result<Settings, SettingsError> {
    edit_settings(dir, |table, _| edit_watch_mode(table, cluster, mode))
}

/// The table edit of [`set_watch_mode`].
fn edit_watch_mode(
    table: &mut toml::Table,
    cluster: Option<&str>,
    mode: Option<WatchMode>,
) -> Result<(), SettingsError> {
    let value = |m: WatchMode| toml::Value::try_from(m);
    match cluster {
        None => {
            let mode = mode.unwrap_or_default();
            table.insert("watch_mode".into(), value(mode)?);
        }
        Some(cluster) => {
            let overrides = table
                .entry("cluster_watch_mode")
                .or_insert_with(|| toml::Value::Table(toml::Table::new()));
            if !overrides.is_table() {
                *overrides = toml::Value::Table(toml::Table::new());
            }
            let overrides = overrides.as_table_mut().expect("a table");
            match mode {
                Some(mode) => {
                    overrides.insert(cluster.to_owned(), value(mode)?);
                }
                None => {
                    overrides.remove(cluster);
                }
            }
        }
    }
    Ok(())
}

/// Replaces `context`'s keep-watching entry (`None` removes it), and writes `settings.toml`.
/// Refuses an entry past [`crate::keep_watching::MAX_WATCHED_CLUSTERS`].
pub fn set_watched_cluster(
    dir: &Path,
    context: &str,
    entry: Option<crate::keep_watching::WatchedCluster>,
) -> Result<Settings, SettingsError> {
    edit_settings(dir, |table, path| {
        let mut current = table
            .get("watched_clusters")
            .cloned()
            .map(crate::keep_watching::watched_entries)
            .unwrap_or_default();
        let kept = take_watched(&mut current, context);
        if let Some(mut entry) = entry {
            if current.len() >= crate::keep_watching::MAX_WATCHED_CLUSTERS {
                return Err(SettingsError::Invalid {
                    path: path.to_owned(),
                    reason: crate::keep_watching::too_many_watched(),
                });
            }
            entry.sign_in = entry.sign_in.or(kept_sign_in(kept, &entry.server));
            current.push(entry);
        }
        current.sort_by(|a, b| a.context.cmp(&b.context));
        table.insert("watched_clusters".into(), toml::Value::try_from(&current)?);
        Ok(())
    })
}

/// Saves `sign_in` as the background sign-in consent of `context`'s keep-watching entry on
/// `server` (`Some`), or removes `server`'s saved consent if it is still exactly `stale`
/// ([`WatchedSignIn::Remove`]), and writes `settings.toml` (#1016). Saving one changes nothing
/// unless that exact entry is there: a consent is never saved for another route, nor brings back
/// an entry turned off meanwhile. Removing one leaves any other consent saved since alone.
pub fn set_watched_sign_in(
    dir: &Path,
    context: &str,
    server: &str,
    change: WatchedSignIn,
) -> Result<Settings, SettingsError> {
    let (saving, sign_in) = match &change {
        WatchedSignIn::Save(saved) => (true, Some(saved.clone())),
        WatchedSignIn::Remove(_) => (false, None),
    };
    let edit = |table: &mut toml::Table, _: &Path| {
        let Some(value) = table.get("watched_clusters").cloned() else {
            return Ok(false);
        };
        let mut current = crate::keep_watching::watched_entries(value);
        let Some(entry) = current
            .iter_mut()
            .find(|entry| entry.context == context && entry.server == server)
        else {
            return Ok(false);
        };
        let wanted = match &change {
            WatchedSignIn::Save(_) => entry.sign_in != sign_in,
            WatchedSignIn::Remove(stale) => entry.sign_in.as_ref() == Some(stale),
        };
        if !wanted {
            return Ok(false);
        }
        entry.sign_in = sign_in.clone();
        table.insert("watched_clusters".into(), toml::Value::try_from(&current)?);
        Ok(true)
    };
    if saving {
        // Saving widens what runs at the next launch: never without the lock.
        edit_settings_locked(dir, edit)
    } else {
        // Removing one is a revocation, which goes ahead as other revocations do.
        edit_settings_if_changed(dir, edit)
    }
}

/// Removes every background sign-in consent saved for `context`, on any route: a revocation,
/// written without waiting for anything else (#1099). Leaves the file untouched when none is
/// saved.
pub fn forget_watched_sign_in(dir: &Path, context: &str) -> Result<Settings, SettingsError> {
    edit_settings_if_changed(dir, |table, _| {
        let Some(value) = table.get("watched_clusters").cloned() else {
            return Ok(false);
        };
        let mut current = crate::keep_watching::watched_entries(value);
        let mut changed = false;
        for entry in current.iter_mut().filter(|entry| entry.context == context) {
            changed |= entry.sign_in.take().is_some();
        }
        if changed {
            table.insert("watched_clusters".into(), toml::Value::try_from(&current)?);
        }
        Ok(changed)
    })
}

/// What [`set_watched_sign_in`] does to an entry's saved background sign-in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchedSignIn {
    Save(crate::keep_watching::SavedSignIn),
    /// Removes the one saved, if it is still this one.
    Remove(crate::keep_watching::SavedSignIn),
}

/// Removes `context`'s entries from `entries`, and gives back the first.
fn take_watched(
    entries: &mut Vec<crate::keep_watching::WatchedCluster>,
    context: &str,
) -> Option<crate::keep_watching::WatchedCluster> {
    let index = entries.iter().position(|entry| entry.context == context)?;
    let taken = entries.remove(index);
    entries.retain(|entry| entry.context != context);
    Some(taken)
}

/// The saved background sign-in of `kept`, an entry being replaced, if the new one is on the same
/// `server`: turning keep watching on again on the same route keeps its consent, as the running
/// app does. Another route never inherits it.
fn kept_sign_in(
    kept: Option<crate::keep_watching::WatchedCluster>,
    server: &str,
) -> Option<crate::keep_watching::SavedSignIn> {
    kept.filter(|kept| kept.server == server)
        .and_then(|kept| kept.sign_in)
}

/// Sets the custom name of `context` (`None` removes it), and writes `settings.toml`. Returns
/// the settings as written. A name [`crate::display::clean_custom_name`] refuses is an error, and
/// so is one with the same [`crate::display::cluster_name_key`] as another cluster's, unless
/// `context` already holds that key: it may keep or re-case its own name even in a file where
/// that name already collides.
pub fn set_cluster_name(
    dir: &Path,
    context: &str,
    name: Option<&str>,
) -> Result<Settings, SettingsError> {
    edit_settings(dir, |table, path| {
        let cleaned = match name {
            Some(name) => Some(crate::display::clean_custom_name(name).ok_or_else(|| {
                SettingsError::Invalid {
                    path: path.to_owned(),
                    reason: format!(
                        "a cluster name has 1 to {} letters, digits or any of {}",
                        crate::display::MAX_CUSTOM_NAME_CHARS,
                        crate::display::CUSTOM_NAME_PUNCTUATION
                    ),
                }
            })?),
            None => None,
        };
        let names = table
            .entry("cluster_names")
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        if !names.is_table() {
            *names = toml::Value::Table(toml::Table::new());
        }
        let entries = names.as_table_mut().expect("a table");
        // Against the file as it is now: another Flint may have taken the name since it was
        // checked, and two clusters with one name would both lose it.
        if let Some(name) = &cleaned {
            let key = crate::display::cluster_name_key(name);
            let holds_key = |value: &toml::Value| {
                value
                    .as_str()
                    .and_then(crate::display::saved_name_key)
                    .is_some_and(|saved| saved == key)
            };
            let its_own = entries.get(context).is_some_and(holds_key);
            let taken = entries
                .iter()
                .any(|(other, value)| other != context && holds_key(value));
            if taken && !its_own {
                return Err(SettingsError::Invalid {
                    path: path.to_owned(),
                    reason: format!("another cluster already goes by {name:?}"),
                });
            }
        }
        match cleaned {
            Some(name) => {
                entries.insert(context.to_owned(), toml::Value::String(name));
            }
            None => {
                entries.remove(context);
            }
        }
        if entries.is_empty() {
            table.remove("cluster_names");
        }
        Ok(())
    })
}

/// Pins or unpins `context` in the sidebar and writes `settings.toml`. Pinning an already pinned
/// context, or unpinning one that is not pinned, writes nothing. Returns the settings as written.
pub fn set_pinned_cluster(
    dir: &Path,
    context: &str,
    pinned: bool,
) -> Result<Settings, SettingsError> {
    edit_settings_if_changed(dir, |table, _| {
        let mut pins = match table.remove("pinned_clusters") {
            Some(toml::Value::Array(pins)) => pins,
            _ => Vec::new(),
        };
        let was = pins.iter().any(|entry| entry.as_str() == Some(context));
        if was != pinned {
            pins.retain(|entry| entry.as_str() != Some(context));
            if pinned {
                pins.push(toml::Value::String(context.to_owned()));
            }
        }
        let changed = was != pinned;
        if !pins.is_empty() {
            table.insert("pinned_clusters".into(), toml::Value::Array(pins));
        }
        Ok(changed)
    })
}

/// Sets the colour tag of `context` at `server` (`None` removes it), and writes `settings.toml`.
/// Its tags at other servers stay, for when the context points back, and so do entries this
/// version cannot read. Removing a tag that has no entry writes nothing, so the file keeps its
/// comments (or stays absent). Returns the settings as written.
pub fn set_cluster_tag(
    dir: &Path,
    context: &str,
    server: &str,
    tag: Option<ClusterTag>,
) -> Result<Settings, SettingsError> {
    let is_this = |entry: &toml::Value| {
        let field = |key| entry.get(key).and_then(toml::Value::as_str);
        field("context") == Some(context) && field("server").is_some_and(|s| same_server(s, server))
    };
    if tag.is_none() {
        let table: toml::Table = load_toml(&dir.join(SETTINGS_FILE))?;
        let tagged = table
            .get("cluster_tags")
            .and_then(toml::Value::as_array)
            .is_some_and(|entries| entries.iter().any(is_this));
        if !tagged {
            return load_settings(dir);
        }
    }
    edit_settings(dir, |table, _| {
        let mut entries = match table.remove("cluster_tags") {
            Some(toml::Value::Array(entries)) => entries,
            _ => Vec::new(),
        };
        entries.retain(|entry| !is_this(entry));
        if let Some(tag) = tag {
            entries.push(toml::Value::try_from(TaggedCluster {
                context: context.to_owned(),
                server: server.to_owned(),
                tag,
            })?);
        }
        if !entries.is_empty() {
            table.insert("cluster_tags".into(), toml::Value::Array(entries));
        }
        Ok(())
    })
}

/// Sets one dashboard threshold, globally (`cluster` is `None`) or for a context at one server,
/// and writes `settings.toml`. `value` `None` clears it, so it follows the next level down;
/// clearing what is not set writes nothing. A value out of range, or a `thresholds` section of
/// the wrong shape, is an error and leaves the file as it is. Returns the settings as written.
pub fn set_threshold(
    dir: &Path,
    cluster: Option<&ClusterPin>,
    metric: ThresholdMetric,
    value: Option<u32>,
) -> Result<Settings, SettingsError> {
    let path = dir.join(SETTINGS_FILE);
    if value.is_none() {
        let mut table: toml::Table = load_toml(&path)?;
        if !edit_threshold(&mut table, &path, cluster, metric, None)? {
            return load_settings(dir);
        }
    }
    edit_settings(dir, |table, path| {
        edit_threshold(table, path, cluster, metric, value).map(drop)
    })
}

/// The table edit of [`set_threshold`]: whether it changed anything.
fn edit_threshold(
    table: &mut toml::Table,
    path: &Path,
    cluster: Option<&ClusterPin>,
    metric: ThresholdMetric,
    value: Option<u32>,
) -> Result<bool, SettingsError> {
    thresholds::write_value(table, cluster, metric, value).map_err(|error| SettingsError::Invalid {
        path: path.to_owned(),
        reason: error.to_string(),
    })
}

/// Sets the appearance and writes `settings.toml`. Returns the settings as written.
pub fn set_appearance(dir: &Path, appearance: Appearance) -> Result<Settings, SettingsError> {
    edit_settings(dir, |table, _| {
        table.insert("appearance".into(), toml::Value::try_from(appearance)?);
        Ok(())
    })
}

/// `size` kept within [`TEXT_SIZE_RANGE`].
pub fn clamp_text_size(size: u32) -> u32 {
    size.clamp(*TEXT_SIZE_RANGE.start(), *TEXT_SIZE_RANGE.end())
}

/// Sets the base text size, kept within [`TEXT_SIZE_RANGE`], and writes `settings.toml`. The
/// default size removes the key. Returns the settings as written.
pub fn set_text_size(dir: &Path, size: u32) -> Result<Settings, SettingsError> {
    let size = clamp_text_size(size);
    edit_settings(dir, |table, _| {
        if size == DEFAULT_TEXT_SIZE {
            table.remove("text_size");
        } else {
            table.insert("text_size".into(), toml::Value::Integer(size.into()));
        }
        Ok(())
    })
}

/// Sets the keymap and writes `settings.toml`. Returns the settings as written.
pub fn set_keymap(dir: &Path, keymap: Keymap) -> Result<Settings, SettingsError> {
    edit_settings(dir, |table, _| {
        table.insert("keymap".into(), toml::Value::try_from(keymap)?);
        Ok(())
    })
}

/// Turns desktop notifications on or off and writes `settings.toml`. Returns the settings as
/// written.
pub fn set_desktop_notifications(dir: &Path, enabled: bool) -> Result<Settings, SettingsError> {
    edit_settings(dir, |table, _| {
        table.insert(
            "desktop_notifications".into(),
            toml::Value::Boolean(enabled),
        );
        Ok(())
    })
}

/// What a [`SettingsWrite`] changes. Two writes of one field replace each other, so the app's
/// Settings draft keeps one edit per field.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SettingsField {
    /// First, so a draft lists (and a log of a save names) the loosening of the write gate first.
    ProtectLocalClusters,
    Appearance,
    Keymap,
    DesktopNotifications,
    WatchMode,
    /// A threshold: global (`cluster` is `None`) or one cluster's override.
    Threshold {
        cluster: Option<ClusterPin>,
        metric: ThresholdMetric,
    },
    /// A cluster's own choice of desktop alerts.
    ClusterAlerts(ClusterPin),
    /// A cluster's own watch mode, by context name.
    ClusterWatchMode(String),
    /// Whether a cluster is kept watched in the background, by context name.
    KeepWatching(String),
    /// Whether a cluster's trouble starts a recording by itself, by context name.
    AutoRecord(String),
    LogBufferLines,
    LogBufferMib,
    LogTotalMib,
    KubeconfigPaths,
    Path,
}

impl SettingsField {
    /// A threshold's field: global (`cluster` is `None`) or one cluster's override. The server is
    /// compared as the setters compare it ([`server_identity`]), so two spellings of one server
    /// are one field.
    pub fn threshold(cluster: Option<&ClusterPin>, metric: ThresholdMetric) -> Self {
        SettingsField::Threshold {
            cluster: cluster.map(pin_identity),
            metric,
        }
    }

    /// A cluster's desktop alerts field, its server compared as [`SettingsField::threshold`]'s.
    pub fn cluster_alerts(cluster: &ClusterPin) -> Self {
        SettingsField::ClusterAlerts(pin_identity(cluster))
    }

    /// Where it is stored in `settings.toml`.
    pub fn key(&self) -> String {
        match self {
            SettingsField::Appearance => "appearance".to_owned(),
            SettingsField::Keymap => "keymap".to_owned(),
            SettingsField::DesktopNotifications => "desktop_notifications".to_owned(),
            SettingsField::WatchMode => "watch_mode".to_owned(),
            SettingsField::Threshold {
                cluster: None,
                metric,
            } => format!("thresholds.{}", metric.key()),
            SettingsField::Threshold {
                cluster: Some(pin),
                metric,
            } => format!("thresholds.clusters.{}.{}", pin.context, metric.key()),
            SettingsField::ClusterAlerts(pin) => format!("cluster_alerts.{}", pin.context),
            SettingsField::ClusterWatchMode(context) => format!("cluster_watch_mode.{context}"),
            SettingsField::KeepWatching(context) => format!("watched_clusters.{context}"),
            SettingsField::AutoRecord(context) => format!("auto_record_clusters.{context}"),
            SettingsField::LogBufferLines => "log_buffer_lines".to_owned(),
            SettingsField::LogBufferMib => "log_buffer_mib".to_owned(),
            SettingsField::LogTotalMib => "log_total_mib".to_owned(),
            SettingsField::KubeconfigPaths => "kubeconfig_paths".to_owned(),
            SettingsField::Path => "path".to_owned(),
            SettingsField::ProtectLocalClusters => "protect_local_clusters".to_owned(),
        }
    }
}

/// One setting, written on its own through its setter: what the app's Settings view holds in
/// its draft and saves ([`crate::CoreHandle::write_settings`]).
///
/// A new setting adds a variant with its arm in each method, and a [`SettingsField`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsWrite {
    Appearance(Appearance),
    Keymap(Keymap),
    DesktopNotifications(bool),
    /// The global watch mode, not a cluster's override.
    WatchMode(WatchMode),
    /// A threshold, global (`cluster` is `None`) or for one cluster; `None` clears it, so it
    /// follows the next level down.
    Threshold {
        cluster: Option<ClusterPin>,
        metric: ThresholdMetric,
        value: Option<u32>,
    },
    /// Whether a cluster posts desktop alerts; `None` follows `desktop_notifications`.
    ClusterAlerts {
        cluster: ClusterPin,
        enabled: Option<bool>,
    },
    /// A cluster's watch mode; `None` follows the global one.
    ClusterWatchMode {
        context: String,
        mode: Option<WatchMode>,
    },
    /// Keeps a cluster watched in the background (ADR-0012), or stops (`on: None`). There is no
    /// global default. The core checks it as it checks the overview's toggle, cap included, and
    /// refuses the whole save if it does not hold; it never lets an exec plugin run.
    KeepWatching {
        context: String,
        on: Option<crate::keep_watching::KeepWatchingOn>,
    },
    /// Starts a recording by itself when the cluster gets into trouble, pinned to `server`
    /// exactly (its grant server, proxy included), or stops doing so (`server: None`). Turning
    /// it on replaces the context's older entry; off removes every entry of the context.
    AutoRecord {
        context: String,
        server: Option<String>,
    },
    /// Lines each log session keeps, within [`LOG_BUFFER_LINES_RANGE`].
    LogBufferLines(u32),
    /// MiB each log session keeps, within [`LOG_BUFFER_MIB_RANGE`].
    LogBufferMib(u32),
    /// MiB all log sessions keep together, within [`LOG_TOTAL_MIB_RANGE`].
    LogTotalMib(u32),
    /// The extra kubeconfig files, in order; empty removes the key.
    KubeconfigPaths(Vec<PathBuf>),
    /// The `PATH` override; `None` uses the login shell's.
    Path(Option<String>),
    /// Whether known local clusters are protected too. Turning it off needs a real file lock and
    /// the settings the person confirmed it over; a save holding it is refused if the file no
    /// longer holds them ([`SettingsWrite::write_all`]).
    ProtectLocalClusters {
        on: bool,
        confirmed: Option<SettingsRevision>,
    },
}

/// The settings a confirmation was asked over: what [`load_settings`] read, as the core last
/// reported it, kept whole (credentials included, which `Debug` leaves out) with the stamp of
/// the file they were read from, so any change to the file since shows, keys this version
/// ignores included. A write that needs that confirmation compares it with the file under the
/// save lock, so it never applies over a file changed since.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsRevision(std::sync::Arc<Settings>);

impl SettingsRevision {
    /// The revision of `settings`.
    pub fn of(settings: &Settings) -> Self {
        SettingsRevision(std::sync::Arc::new(settings.clone()))
    }

    /// Whether `settings`, read from the file stamped `held`, are the ones confirmed, from that
    /// same file. Settings with no stamp were read from no known file, and match none.
    fn holds(&self, settings: &Settings, held: &FileStamp) -> bool {
        *self.0 == *settings && self.0.file_stamp.matches(held)
    }
}

impl SettingsWrite {
    /// The field it changes.
    pub fn field(&self) -> SettingsField {
        match self {
            SettingsWrite::Appearance(_) => SettingsField::Appearance,
            SettingsWrite::Keymap(_) => SettingsField::Keymap,
            SettingsWrite::DesktopNotifications(_) => SettingsField::DesktopNotifications,
            SettingsWrite::WatchMode(_) => SettingsField::WatchMode,
            SettingsWrite::Threshold {
                cluster, metric, ..
            } => SettingsField::threshold(cluster.as_ref(), *metric),
            SettingsWrite::ClusterAlerts { cluster, .. } => SettingsField::cluster_alerts(cluster),
            SettingsWrite::ClusterWatchMode { context, .. } => {
                SettingsField::ClusterWatchMode(context.clone())
            }
            SettingsWrite::KeepWatching { context, .. } => {
                SettingsField::KeepWatching(context.clone())
            }
            SettingsWrite::AutoRecord { context, .. } => SettingsField::AutoRecord(context.clone()),
            SettingsWrite::LogBufferLines(_) => SettingsField::LogBufferLines,
            SettingsWrite::LogBufferMib(_) => SettingsField::LogBufferMib,
            SettingsWrite::LogTotalMib(_) => SettingsField::LogTotalMib,
            SettingsWrite::KubeconfigPaths(_) => SettingsField::KubeconfigPaths,
            SettingsWrite::Path(_) => SettingsField::Path,
            SettingsWrite::ProtectLocalClusters { .. } => SettingsField::ProtectLocalClusters,
        }
    }

    /// What it changes, for an error message.
    pub fn what(&self) -> &'static str {
        match self {
            SettingsWrite::Appearance(_) => "the appearance",
            SettingsWrite::Keymap(_) => "the keymap",
            SettingsWrite::DesktopNotifications(_) => "desktop notifications",
            SettingsWrite::WatchMode(_) => "the watch mode",
            SettingsWrite::Threshold { .. } => "the threshold",
            SettingsWrite::ClusterAlerts { .. } => "the cluster's alerts",
            SettingsWrite::ClusterWatchMode { .. } => "the cluster's watch mode",
            SettingsWrite::KeepWatching { .. } => "keep watching",
            SettingsWrite::AutoRecord { .. } => "automatic recording",
            SettingsWrite::LogBufferLines(_) => "the log buffer size",
            SettingsWrite::LogBufferMib(_) => "the log buffer memory",
            SettingsWrite::LogTotalMib(_) => "the total log memory",
            SettingsWrite::KubeconfigPaths(_) => "the kubeconfig paths",
            SettingsWrite::Path(_) => "the PATH override",
            SettingsWrite::ProtectLocalClusters { .. } => "local cluster protection",
        }
    }

    /// Whether `settings` already hold it, so writing it would change nothing.
    pub fn holds_in(&self, settings: &Settings) -> bool {
        match self {
            SettingsWrite::Appearance(a) => settings.appearance == *a,
            SettingsWrite::Keymap(k) => settings.keymap == *k,
            SettingsWrite::DesktopNotifications(on) => settings.desktop_notifications == Some(*on),
            SettingsWrite::WatchMode(m) => settings.watch_mode == *m,
            SettingsWrite::Threshold {
                cluster,
                metric,
                value,
            } => settings.thresholds.explicit(cluster.as_ref(), *metric) == *value,
            SettingsWrite::ClusterAlerts { cluster, enabled } => {
                settings.cluster_alerts_choice(&cluster.context, Some(&cluster.server)) == *enabled
            }
            SettingsWrite::ClusterWatchMode { context, mode } => {
                settings.cluster_watch_mode.get(context) == mode.as_ref()
            }
            SettingsWrite::KeepWatching { context, on } => {
                let mut entries = settings
                    .watched_clusters
                    .iter()
                    .filter(|entry| entry.context == *context);
                match on {
                    Some(on) => entries.any(|entry| entry.server == on.server),
                    None => entries.next().is_none(),
                }
            }
            SettingsWrite::AutoRecord { context, server } => {
                let entries: Vec<_> = settings
                    .auto_record_clusters
                    .iter()
                    .filter(|e| e.context == *context)
                    .collect();
                match server {
                    Some(server) => entries.len() == 1 && entries[0].server == *server,
                    None => entries.is_empty(),
                }
            }
            SettingsWrite::LogBufferLines(n) => settings.log_buffer_lines == *n,
            SettingsWrite::LogBufferMib(n) => settings.log_buffer_mib == *n,
            SettingsWrite::LogTotalMib(n) => settings.log_total_mib == *n,
            SettingsWrite::KubeconfigPaths(paths) => settings.kubeconfig_paths == *paths,
            SettingsWrite::Path(path) => settings.path == *path,
            SettingsWrite::ProtectLocalClusters { on, .. } => {
                settings.protect_local_clusters == *on
            }
        }
    }

    /// Applies it to `settings` in memory, as [`SettingsWrite::write`] does to the file.
    pub fn apply(&self, settings: &mut Settings) {
        match self {
            SettingsWrite::Appearance(a) => settings.appearance = *a,
            SettingsWrite::Keymap(k) => settings.keymap = *k,
            SettingsWrite::DesktopNotifications(on) => settings.desktop_notifications = Some(*on),
            SettingsWrite::WatchMode(m) => settings.watch_mode = *m,
            SettingsWrite::Threshold {
                cluster,
                metric,
                value,
            } => {
                // Out of range, the file write is refused too: nothing changes either way.
                let _ = settings.thresholds.set(cluster.as_ref(), *metric, *value);
            }
            SettingsWrite::ClusterAlerts { cluster, enabled } => {
                settings.cluster_alerts.retain(|e| {
                    !(e.context == cluster.context && same_server(&e.server, &cluster.server))
                });
                if let Some(enabled) = enabled {
                    settings.cluster_alerts.push(ClusterAlerts {
                        context: cluster.context.clone(),
                        server: cluster.server.clone(),
                        enabled: *enabled,
                    });
                }
            }
            SettingsWrite::ClusterWatchMode { context, mode } => match mode {
                Some(mode) => {
                    settings.cluster_watch_mode.insert(context.clone(), *mode);
                }
                None => {
                    settings.cluster_watch_mode.remove(context);
                }
            },
            SettingsWrite::KeepWatching { context, on } => {
                put_watched(&mut settings.watched_clusters, context, on.as_ref());
            }
            SettingsWrite::AutoRecord { context, server } => {
                put_auto_record(
                    &mut settings.auto_record_clusters,
                    context,
                    server.as_deref(),
                );
            }
            SettingsWrite::LogBufferLines(n) => settings.log_buffer_lines = *n,
            SettingsWrite::LogBufferMib(n) => settings.log_buffer_mib = *n,
            SettingsWrite::LogTotalMib(n) => settings.log_total_mib = *n,
            SettingsWrite::KubeconfigPaths(paths) => settings.kubeconfig_paths = paths.clone(),
            SettingsWrite::Path(path) => settings.path = path.clone(),
            SettingsWrite::ProtectLocalClusters { on, .. } => settings.protect_local_clusters = *on,
        }
    }

    /// Applies it to `table`, the contents of `settings.toml` at `path`, as its setter does:
    /// whether it changed anything. Turning protection off is checked against its confirmation
    /// by [`SettingsWrite::write_all`], before any edit.
    fn edit(&self, table: &mut toml::Table, path: &Path) -> Result<bool, SettingsError> {
        match self {
            SettingsWrite::Appearance(a) => {
                table.insert("appearance".into(), toml::Value::try_from(a)?);
            }
            SettingsWrite::Keymap(k) => {
                table.insert("keymap".into(), toml::Value::try_from(k)?);
            }
            SettingsWrite::DesktopNotifications(on) => {
                table.insert("desktop_notifications".into(), toml::Value::Boolean(*on));
            }
            SettingsWrite::WatchMode(m) => edit_watch_mode(table, None, Some(*m))?,
            SettingsWrite::Threshold {
                cluster,
                metric,
                value,
            } => return edit_threshold(table, path, cluster.as_ref(), *metric, *value),
            SettingsWrite::ClusterAlerts { cluster, enabled } => {
                return edit_cluster_alerts(table, &cluster.context, &cluster.server, *enabled);
            }
            SettingsWrite::ClusterWatchMode { context, mode } => {
                edit_watch_mode(table, Some(context), *mode)?;
            }
            SettingsWrite::KeepWatching { context, on } => {
                let mut entries = table
                    .get("watched_clusters")
                    .cloned()
                    .map(crate::keep_watching::watched_entries)
                    .unwrap_or_default();
                let before = entries.clone();
                put_watched(&mut entries, context, on.as_ref());
                if entries == before {
                    return Ok(false);
                }
                if entries.is_empty() {
                    table.remove("watched_clusters");
                } else {
                    table.insert("watched_clusters".into(), toml::Value::try_from(&entries)?);
                }
            }
            SettingsWrite::AutoRecord { context, server } => {
                return edit_auto_record(table, context, server.as_deref());
            }
            SettingsWrite::LogBufferLines(n) => {
                edit_bounded(table, path, "log_buffer_lines", *n, LOG_BUFFER_LINES_RANGE)?;
            }
            SettingsWrite::LogBufferMib(n) => {
                edit_bounded(table, path, "log_buffer_mib", *n, LOG_BUFFER_MIB_RANGE)?;
            }
            SettingsWrite::LogTotalMib(n) => {
                edit_bounded(table, path, "log_total_mib", *n, LOG_TOTAL_MIB_RANGE)?;
            }
            SettingsWrite::KubeconfigPaths(paths) => edit_kubeconfig_paths(table, path, paths)?,
            SettingsWrite::Path(value) => edit_path_override(table, path, value.as_deref())?,
            SettingsWrite::ProtectLocalClusters { on, .. } => {
                table.insert("protect_local_clusters".into(), toml::Value::Boolean(*on));
            }
        }
        Ok(true)
    }

    /// Writes all of `writes` to `settings.toml` in `dir` as one save: read, edited and written
    /// once under the save lock, so either every one is written or none is, and the settings
    /// returned never show some of them without the others.
    ///
    /// A save that turns local cluster protection off loosens the write gate: it refuses without
    /// a real lock rather than risk overwriting a concurrent save, and, under that lock and before
    /// any edit, refuses unless the file holds the settings it was confirmed over (or if no
    /// confirmation came with it). Turning protection on is a revocation and goes through even
    /// where file locks are unsupported.
    pub fn write_all(dir: &Path, writes: &[SettingsWrite]) -> Result<Settings, SettingsError> {
        Self::write_all_with(dir, writes, try_flock)
    }

    fn write_all_with(
        dir: &Path,
        writes: &[SettingsWrite],
        try_lock: TryLock,
    ) -> Result<Settings, SettingsError> {
        let unprotect = writes.iter().find_map(|write| match write {
            SettingsWrite::ProtectLocalClusters {
                on: false,
                confirmed,
            } => Some(confirmed),
            _ => None,
        });
        let edit = |table: &mut toml::Table, path: &Path, held: &FileStamp| {
            if let Some(confirmed) = unprotect {
                check_confirmed(table, held, path, confirmed.as_ref())?;
            }
            let mut changed = false;
            for write in writes {
                changed |= write.edit(table, path)?;
            }
            check_watched_cap(table, path, writes)?;
            Ok(changed)
        };
        if unprotect.is_some() {
            edit_settings_locked_stamped(dir, try_lock, edit)
        } else {
            let path = dir.join(SETTINGS_FILE);
            let lock = lock_for_save(&path, try_lock)?;
            edit_locked_stamped(&path, &lock, edit)
        }
    }

    /// Writes it to `settings.toml` in `dir`, through the same setter the other controls use.
    pub fn write(&self, dir: &Path) -> Result<Settings, SettingsError> {
        match self {
            SettingsWrite::Appearance(a) => set_appearance(dir, *a),
            SettingsWrite::Keymap(k) => set_keymap(dir, *k),
            SettingsWrite::DesktopNotifications(on) => set_desktop_notifications(dir, *on),
            SettingsWrite::WatchMode(m) => set_watch_mode(dir, None, Some(*m)),
            SettingsWrite::Threshold {
                cluster,
                metric,
                value,
            } => set_threshold(dir, cluster.as_ref(), *metric, *value),
            SettingsWrite::ClusterAlerts { cluster, enabled } => {
                set_cluster_alerts(dir, &cluster.context, &cluster.server, *enabled)
            }
            SettingsWrite::ClusterWatchMode { context, mode } => {
                set_watch_mode(dir, Some(context), *mode)
            }
            SettingsWrite::KeepWatching { .. }
            | SettingsWrite::AutoRecord { .. }
            | SettingsWrite::LogBufferLines(_)
            | SettingsWrite::LogBufferMib(_)
            | SettingsWrite::LogTotalMib(_)
            | SettingsWrite::KubeconfigPaths(_)
            | SettingsWrite::Path(_)
            | SettingsWrite::ProtectLocalClusters { .. } => {
                Self::write_all(dir, std::slice::from_ref(self))
            }
        }
    }
}

/// Puts `context`'s keep-watching entry in `entries` (`on: None` removes it), kept in context
/// order as [`set_watched_cluster`] keeps them.
fn put_watched(
    entries: &mut Vec<crate::keep_watching::WatchedCluster>,
    context: &str,
    on: Option<&crate::keep_watching::KeepWatchingOn>,
) {
    let kept = take_watched(entries, context);
    if let Some(on) = on {
        let mut entry = crate::keep_watching::WatchedCluster::new(context, on.server.clone());
        entry.sign_in = kept_sign_in(kept, &on.server);
        entries.push(entry);
    }
    entries.sort_by(|a, b| a.context.cmp(&b.context));
}

/// Refuses a save that turns keep watching on for a cluster and leaves `table` with more than
/// [`crate::keep_watching::MAX_WATCHED_CLUSTERS`] entries, checked once all of `writes` are in, so
/// one turned off in the same save makes room. A save that turns none on is never refused here.
fn check_watched_cap(
    table: &toml::Table,
    path: &Path,
    writes: &[SettingsWrite],
) -> Result<(), SettingsError> {
    let turns_on = writes
        .iter()
        .any(|write| matches!(write, SettingsWrite::KeepWatching { on: Some(_), .. }));
    let count = table.get("watched_clusters").cloned().map_or(0, |value| {
        crate::keep_watching::watched_entries(value).len()
    });
    if turns_on && count > crate::keep_watching::MAX_WATCHED_CLUSTERS {
        return Err(SettingsError::Invalid {
            path: path.to_owned(),
            reason: crate::keep_watching::too_many_watched(),
        });
    }
    Ok(())
}

/// Refuses unless `table`, the file as read under the save lock, holds the settings `confirmed`
/// stands for, and `held`, that file's stamp, is the one they were read from: turning protection
/// off was confirmed over that file, and over no other, even one differing only in keys this
/// version ignores.
fn check_confirmed(
    table: &toml::Table,
    held: &FileStamp,
    path: &Path,
    confirmed: Option<&SettingsRevision>,
) -> Result<(), SettingsError> {
    let settings: Settings = toml::Value::Table(table.clone())
        .try_into()
        .map_err(|source| SettingsError::Parse {
            path: path.to_owned(),
            source,
        })?;
    if confirmed.is_some_and(|c| c.holds(&settings, held)) {
        Ok(())
    } else {
        Err(SettingsError::ProtectionConfirmationStale)
    }
}

/// Puts `context`'s automatic recording entry in `entries`, at `server` exactly, or removes every
/// entry of `context` (`server: None`).
fn put_auto_record(entries: &mut Vec<AutoRecordCluster>, context: &str, server: Option<&str>) {
    entries.retain(|e| e.context != context);
    if let Some(server) = server {
        entries.push(AutoRecordCluster {
            context: context.to_owned(),
            server: server.to_owned(),
        });
        entries.sort();
    }
}

/// The table edit of [`SettingsWrite::AutoRecord`]: whether it changed anything. Entries this
/// version cannot read stay, unless they are of `context`.
fn edit_auto_record(
    table: &mut toml::Table,
    context: &str,
    server: Option<&str>,
) -> Result<bool, SettingsError> {
    let mut entries = match table.remove("auto_record_clusters") {
        Some(toml::Value::Array(entries)) => entries,
        _ => Vec::new(),
    };
    let before = entries.clone();
    entries.retain(|e| e.get("context").and_then(toml::Value::as_str) != Some(context));
    if let Some(server) = server {
        entries.push(toml::Value::try_from(AutoRecordCluster {
            context: context.to_owned(),
            server: server.to_owned(),
        })?);
    }
    let changed = entries != before;
    if !entries.is_empty() {
        table.insert("auto_record_clusters".into(), toml::Value::Array(entries));
    }
    Ok(changed)
}

/// Turns automatic recording on for `context` at exactly `server` (`Some`), or off (`None`),
/// and writes `settings.toml`. Returns the settings as written.
pub fn set_auto_record(
    dir: &Path,
    context: &str,
    server: Option<&str>,
) -> Result<Settings, SettingsError> {
    SettingsWrite::AutoRecord {
        context: context.to_owned(),
        server: server.map(str::to_owned),
    }
    .write(dir)
}

/// Sets whether `context` at `server` posts desktop alerts (`None` follows the global setting)
/// and writes `settings.toml`. Clearing what is not set writes nothing. Returns the settings as
/// written.
pub fn set_cluster_alerts(
    dir: &Path,
    context: &str,
    server: &str,
    enabled: Option<bool>,
) -> Result<Settings, SettingsError> {
    if enabled.is_none() {
        let table: toml::Table = load_toml(&dir.join(SETTINGS_FILE))?;
        let chosen = table
            .get("cluster_alerts")
            .and_then(toml::Value::as_array)
            .is_some_and(|entries| entries.iter().any(|e| is_alerts_of(e, context, server)));
        if !chosen {
            return load_settings(dir);
        }
    }
    edit_settings(dir, |table, _| {
        edit_cluster_alerts(table, context, server, enabled).map(drop)
    })
}

/// Whether `entry` of `cluster_alerts` is `context`'s at `server`.
fn is_alerts_of(entry: &toml::Value, context: &str, server: &str) -> bool {
    let field = |key| entry.get(key).and_then(toml::Value::as_str);
    field("context") == Some(context) && field("server").is_some_and(|s| same_server(s, server))
}

/// The table edit of [`set_cluster_alerts`]: whether it changed anything.
fn edit_cluster_alerts(
    table: &mut toml::Table,
    context: &str,
    server: &str,
    enabled: Option<bool>,
) -> Result<bool, SettingsError> {
    let mut entries = match table.remove("cluster_alerts") {
        Some(toml::Value::Array(entries)) => entries,
        _ => Vec::new(),
    };
    let before = entries.len();
    entries.retain(|entry| !is_alerts_of(entry, context, server));
    let removed = entries.len() != before;
    if let Some(enabled) = enabled {
        entries.push(toml::Value::try_from(ClusterAlerts {
            context: context.to_owned(),
            server: server.to_owned(),
            enabled,
        })?);
    }
    if !entries.is_empty() {
        table.insert("cluster_alerts".into(), toml::Value::Array(entries));
    }
    Ok(removed || enabled.is_some())
}

/// Sets the lines each log session keeps and writes `settings.toml`. A value outside
/// [`LOG_BUFFER_LINES_RANGE`] is refused, not clamped. Returns the settings as written.
pub fn set_log_buffer_lines(dir: &Path, lines: u32) -> Result<Settings, SettingsError> {
    SettingsWrite::LogBufferLines(lines).write(dir)
}

/// Sets the MiB of memory each log session's lines may take and writes `settings.toml`. A value
/// outside [`LOG_BUFFER_MIB_RANGE`] is refused. Returns the settings as written.
pub fn set_log_buffer_mib(dir: &Path, mib: u32) -> Result<Settings, SettingsError> {
    SettingsWrite::LogBufferMib(mib).write(dir)
}

/// Sets the MiB of memory all log sessions together may take and writes `settings.toml`. A value
/// outside [`LOG_TOTAL_MIB_RANGE`] is refused. Returns the settings as written.
pub fn set_log_total_mib(dir: &Path, mib: u32) -> Result<Settings, SettingsError> {
    SettingsWrite::LogTotalMib(mib).write(dir)
}

/// Sets `key = value` in `table` once `value` is within `range`.
fn edit_bounded(
    table: &mut toml::Table,
    path: &Path,
    key: &'static str,
    value: u32,
    range: std::ops::RangeInclusive<u32>,
) -> Result<(), SettingsError> {
    if !range.contains(&value) {
        return Err(SettingsError::Invalid {
            path: path.to_owned(),
            reason: format!(
                "{key} must be from {} to {}, not {value}",
                range.start(),
                range.end()
            ),
        });
    }
    table.insert(key.into(), toml::Value::Integer(value.into()));
    Ok(())
}

/// Whether `path` may be stored as a path setting: absolute, or under the home folder as `~/…`
/// (or `~` itself), which Flint expands.
pub fn is_storable_path(path: &Path) -> bool {
    path.is_absolute() || path.starts_with("~")
}

/// Sets the extra kubeconfig files and writes `settings.toml`; an empty list removes the key.
/// Each entry the file does not list yet must be absolute or start with `~`, and may not be
/// listed twice; the entries it already lists stay accepted as they are, so a list edited by hand
/// can still be added to. The clusters reload as after a hand edit. Returns the settings as
/// written.
pub fn set_kubeconfig_paths(dir: &Path, paths: &[PathBuf]) -> Result<Settings, SettingsError> {
    SettingsWrite::KubeconfigPaths(paths.to_vec()).write(dir)
}

/// The table edit of [`set_kubeconfig_paths`].
fn edit_kubeconfig_paths(
    table: &mut toml::Table,
    path: &Path,
    paths: &[PathBuf],
) -> Result<(), SettingsError> {
    let invalid = |reason: String| SettingsError::Invalid {
        path: path.to_owned(),
        reason,
    };
    let saved: Vec<PathBuf> = match table.get("kubeconfig_paths") {
        Some(list) => list.clone().try_into().unwrap_or_default(),
        None => Vec::new(),
    };
    let count = |list: &[PathBuf], p: &PathBuf| list.iter().filter(|q| *q == p).count();
    if let Some(bad) = paths
        .iter()
        .find(|p| !saved.contains(p) && !is_storable_path(p))
    {
        return Err(invalid(format!(
            "kubeconfig path {} must be absolute or start with ~",
            bad.display()
        )));
    }
    if let Some(twice) = paths
        .iter()
        .find(|p| count(paths, p) > count(&saved, p).max(1))
    {
        return Err(invalid(format!(
            "kubeconfig path {} is listed twice",
            twice.display()
        )));
    }
    if paths.is_empty() {
        table.remove("kubeconfig_paths");
    } else {
        table.insert(
            "kubeconfig_paths".into(),
            toml::Value::try_from(paths.to_vec())?,
        );
    }
    Ok(())
}

/// Sets the `PATH` override and writes `settings.toml`; `None` removes it. Every entry must be an
/// absolute folder: an empty or relative one would run programs from wherever Flint's working
/// folder is. Applies after a restart. Returns the settings as written.
pub fn set_path_override(dir: &Path, path: Option<&str>) -> Result<Settings, SettingsError> {
    SettingsWrite::Path(path.map(str::to_owned)).write(dir)
}

/// The table edit of [`set_path_override`].
fn edit_path_override(
    table: &mut toml::Table,
    file: &Path,
    path: Option<&str>,
) -> Result<(), SettingsError> {
    if path.is_some_and(|path| path.contains('\0')) {
        return Err(SettingsError::Invalid {
            path: file.to_owned(),
            reason: "the PATH override must not contain a NUL character".to_owned(),
        });
    }
    if let Some(path) = path
        && let Some(bad) = path
            .split(':')
            .find(|entry| !Path::new(entry).is_absolute())
    {
        return Err(SettingsError::Invalid {
            path: file.to_owned(),
            reason: format!("every PATH entry must be an absolute folder, not \"{bad}\""),
        });
    }
    match path {
        Some(path) => table.insert("path".into(), toml::Value::String(path.to_owned())),
        None => table.remove("path"),
    };
    Ok(())
}

/// Turns protection of known local clusters on or off and writes `settings.toml`. Returns the
/// settings as written. Turning it off needs `confirmed` to be the settings the file holds
/// ([`SettingsWrite::write_all`]).
pub fn set_protect_local_clusters(
    dir: &Path,
    on: bool,
    confirmed: Option<SettingsRevision>,
) -> Result<Settings, SettingsError> {
    SettingsWrite::ProtectLocalClusters { on, confirmed }.write(dir)
}

#[cfg(test)]
fn set_protect_local_clusters_with(
    dir: &Path,
    on: bool,
    confirmed: Option<SettingsRevision>,
    try_lock: TryLock,
) -> Result<Settings, SettingsError> {
    SettingsWrite::write_all_with(
        dir,
        &[SettingsWrite::ProtectLocalClusters { on, confirmed }],
        try_lock,
    )
}

/// Reads `settings.toml`, lets `edit` change it as a TOML table, checks the result still parses
/// as [`Settings`], and writes it. A file that does not load today is left as it is, so an edit
/// cannot bring its other values into effect. Keys this version does not know survive; comments
/// and formatting are not preserved.
///
/// The read, the edit and the write happen under [`SaveLock`], so saves from several Flint
/// processes apply one after another, each to what the last one wrote. This can wait up to
/// [`SAVE_LOCK_WAIT`]: call it off the UI thread and off async workers.
pub(crate) fn edit_settings(
    dir: &Path,
    edit: impl FnOnce(&mut toml::Table, &Path) -> Result<(), SettingsError>,
) -> Result<Settings, SettingsError> {
    edit_settings_if_changed(dir, |table, path| edit(table, path).map(|()| true))
}

/// [`edit_settings`] for an edit that may find nothing to do once it holds the lock: when `edit`
/// returns `false`, the file is not written, or created, and the settings it holds are returned.
pub(crate) fn edit_settings_if_changed(
    dir: &Path,
    edit: impl FnOnce(&mut toml::Table, &Path) -> Result<bool, SettingsError>,
) -> Result<Settings, SettingsError> {
    let path = dir.join(SETTINGS_FILE);
    let lock = lock_for_save(&path, try_flock)?;
    edit_locked(&path, &lock, edit)
}

/// [`edit_settings_if_changed`] that refuses to go on without a real lock: for an edit that is no
/// revocation, where failing is safer than overwriting a concurrent save.
pub(crate) fn edit_settings_locked(
    dir: &Path,
    edit: impl FnOnce(&mut toml::Table, &Path) -> Result<bool, SettingsError>,
) -> Result<Settings, SettingsError> {
    edit_settings_locked_with(dir, try_flock, edit)
}

fn edit_settings_locked_with(
    dir: &Path,
    try_lock: TryLock,
    edit: impl FnOnce(&mut toml::Table, &Path) -> Result<bool, SettingsError>,
) -> Result<Settings, SettingsError> {
    edit_settings_locked_stamped(dir, try_lock, |table, path, _| edit(table, path))
}

/// [`edit_settings_locked_with`] whose `edit` is also given the stamp of the file as read under
/// the lock.
fn edit_settings_locked_stamped(
    dir: &Path,
    try_lock: TryLock,
    edit: impl FnOnce(&mut toml::Table, &Path, &FileStamp) -> Result<bool, SettingsError>,
) -> Result<Settings, SettingsError> {
    let path = dir.join(SETTINGS_FILE);
    let lock = lock_for_save(&path, try_lock)?;
    if lock.file.is_none() {
        return Err(SettingsError::Write {
            path,
            source: io::Error::new(
                io::ErrorKind::Unsupported,
                "this folder does not support file locks",
            ),
        });
    }
    edit_locked_stamped(&path, &lock, edit)
}

/// The read, edit and write of [`edit_settings_if_changed`], all on the file `lock` was taken
/// for. If `path` has come to lead elsewhere by the time of the write, nothing is written.
fn edit_locked(
    path: &Path,
    lock: &SaveLock,
    edit: impl FnOnce(&mut toml::Table, &Path) -> Result<bool, SettingsError>,
) -> Result<Settings, SettingsError> {
    edit_locked_stamped(path, lock, |table, path, _| edit(table, path))
}

/// [`edit_locked`] whose `edit` is also given the stamp of the file as read under the lock. The
/// settings returned carry the stamp of the file as it is after the save.
fn edit_locked_stamped(
    path: &Path,
    lock: &SaveLock,
    edit: impl FnOnce(&mut toml::Table, &Path, &FileStamp) -> Result<bool, SettingsError>,
) -> Result<Settings, SettingsError> {
    let read = read_settings_text(&lock.target)?;
    let held = FileStamp::of(read.as_deref());
    let mut table = match &read {
        Some(text) => parse_settings(text, path)?.1,
        None => toml::Table::new(),
    };
    let changed = edit(&mut table, path, &held)?;
    let text = toml::to_string_pretty(&table)?;
    let mut settings: Settings = toml::from_str(&text).map_err(|source| SettingsError::Parse {
        path: path.to_owned(),
        source,
    })?;
    if !changed {
        settings.file_stamp = held;
        return Ok(settings);
    }
    write_locked_settings(path, lock, &text, settings)
}

fn write_locked_settings(
    path: &Path,
    lock: &SaveLock,
    text: &str,
    mut settings: Settings,
) -> Result<Settings, SettingsError> {
    let write_error = |source| SettingsError::Write {
        path: path.to_owned(),
        source,
    };
    if !lock.is_current(path).map_err(write_error)? {
        return Err(write_error(io::Error::other(
            "the settings file was moved during the save; try again",
        )));
    }
    write_atomic(&lock.target, text, DanglingLink::Keep)?;
    settings.file_stamp = FileStamp::of(Some(text));
    Ok(settings)
}

/// How long a save waits for another process's save before it fails.
const SAVE_LOCK_WAIT: Duration = Duration::from_secs(2);

/// An exclusive `flock` serializing saves of one settings file. It is on a separate file, because
/// a save replaces the settings file and with it any lock held on it. The OS releases it when the
/// holder exits, however that happens.
struct SaveLock {
    /// Closing it releases the lock. `None` on a filesystem without file locks, where the save
    /// goes ahead unserialized: refusing it would make a revocation impossible there.
    file: Option<std::fs::File>,
    /// The file this lock is for: what the save reads and replaces.
    target: PathBuf,
}

/// One non-blocking attempt at the lock on an open file.
type TryLock = fn(&std::fs::File) -> io::Result<()>;

fn try_flock(file: &std::fs::File) -> io::Result<()> {
    use std::os::fd::AsRawFd as _;
    // SAFETY: flock on a descriptor `file` owns.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

impl SaveLock {
    /// Takes the lock for the settings file at `settings`, trying for up to `wait`.
    #[cfg(test)]
    fn take(settings: &Path, wait: Duration) -> io::Result<Self> {
        Self::take_with(settings, wait, try_flock)
    }

    /// Takes the lock on the lock file that belongs to `settings` once it is held: a link may be
    /// pointed elsewhere, or the lock file replaced, during the wait, so both are checked again
    /// and a stale lock is dropped for the current one, all within `wait`.
    fn take_with(settings: &Path, wait: Duration, try_lock: TryLock) -> io::Result<Self> {
        let deadline = Instant::now() + wait;
        loop {
            let file = open_save_lock(&save_lock_path(&save_target(settings)))?;
            match wait_for_lock(&file, deadline, try_lock) {
                Ok(()) => {}
                Err(error) if locks_unsupported(&error) => {
                    tracing::warn!("saving settings without a lock: file locks are unsupported");
                    return Ok(SaveLock {
                        file: None,
                        target: save_target(settings),
                    });
                }
                Err(error) => return Err(error),
            }
            let target = save_target(settings);
            if names_open_file(&save_lock_path(&target), &file)? {
                return Ok(SaveLock {
                    file: Some(file),
                    target,
                });
            }
            drop(file);
            if Instant::now() >= deadline {
                return Err(save_lock_timeout());
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Whether `settings` still leads to the file this lock is for.
    fn is_current(&self, settings: &Path) -> io::Result<bool> {
        let target = save_target(settings);
        match &self.file {
            Some(file) => names_open_file(&save_lock_path(&target), file),
            None => Ok(target == self.target),
        }
    }
}

/// Opens (creating it if needed) the lock file at `path`.
fn open_save_lock(path: &Path) -> io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Non-blocking, so that something other than a regular file here cannot hang the open.
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the settings lock is not a regular file",
        ));
    }
    Ok(file)
}

/// Tries `try_lock` until it succeeds or `deadline` passes.
fn wait_for_lock(file: &std::fs::File, deadline: Instant, try_lock: TryLock) -> io::Result<()> {
    loop {
        let error = match try_lock(file) {
            Ok(()) => return Ok(()),
            Err(error) => error,
        };
        match error.kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::WouldBlock => {}
            _ => return Err(error),
        }
        if Instant::now() >= deadline {
            return Err(save_lock_timeout());
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn save_lock_timeout() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "another Flint is still saving settings; try again",
    )
}

/// Whether `error` says this filesystem has no file locks, as opposed to a lock that failed.
fn locks_unsupported(error: &io::Error) -> bool {
    error
        .raw_os_error()
        .is_some_and(|code| [libc::ENOLCK, libc::ENOTSUP, libc::EOPNOTSUPP].contains(&code))
}

/// Whether `path` is the open `file` (false when it is gone or replaced).
fn names_open_file(path: &Path, file: &std::fs::File) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt as _;
    let open = file.metadata()?;
    match std::fs::symlink_metadata(path) {
        Ok(current) => Ok(open.dev() == current.dev() && open.ino() == current.ino()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// The file a save of `settings` really replaces: through any symlink, or `settings` itself
/// if it does not exist yet.
fn save_target(settings: &Path) -> PathBuf {
    std::fs::canonicalize(settings).unwrap_or_else(|_| settings.to_owned())
}

/// The lock file beside `target` (see [`save_target`]), so paths that link to one settings file
/// share one lock, and a directory a save can write to is also one that can hold the lock.
fn save_lock_path(target: &Path) -> PathBuf {
    let mut path = target.as_os_str().to_owned();
    path.push(".lock");
    path.into()
}

/// [`SaveLock::take_with`] for a save. A dangling link fails as unreadable before anything is
/// created beside it. If the lock cannot be set up, a settings file that cannot be read is
/// reported as that. A timeout reads nothing: the holder may be stuck on that same read.
fn lock_for_save(path: &Path, try_lock: TryLock) -> Result<SaveLock, SettingsError> {
    if behind_dangling_link(path) {
        read_settings_text(path)?;
    }
    SaveLock::take_with(path, SAVE_LOCK_WAIT, try_lock).or_else(|source| {
        if source.kind() != io::ErrorKind::TimedOut {
            read_settings_text(path)?;
        }
        Err(SettingsError::Write {
            path: path.to_owned(),
            source,
        })
    })
}

fn load_toml<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> Result<T, SettingsError> {
    match read_toml(path)? {
        Some(text) => parse_toml(&text, path),
        None => Ok(T::default()),
    }
}

/// The text of the file at `path`, or `None` if there is no file.
fn read_toml(path: &Path) -> Result<Option<String>, SettingsError> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        // A missing file is a fresh install. A symlink whose target is missing is not: the
        // user keeps the file elsewhere, and it may have said something (such as
        // `protect_local_clusters`) that defaults would quietly undo.
        Err(e) if e.kind() == io::ErrorKind::NotFound && path.symlink_metadata().is_err() => {
            Ok(None)
        }
        Err(source) => Err(SettingsError::Read {
            path: path.to_owned(),
            source,
        }),
    }
}

/// The text of `settings.toml`, or `None` on a first run. A config directory reached through a
/// link that leads nowhere is not a first run: the file may be there once the link resolves.
fn read_settings_text(path: &Path) -> Result<Option<String>, SettingsError> {
    let text = read_toml(path)?;
    if text.is_none() && behind_dangling_link(path) {
        return Err(SettingsError::Read {
            path: path.to_owned(),
            source: io::ErrorKind::NotFound.into(),
        });
    }
    Ok(text)
}

/// Whether the deepest part of `path` that exists is a link that cannot be followed.
fn behind_dangling_link(path: &Path) -> bool {
    path.ancestors()
        .find(|p| {
            !p.symlink_metadata()
                .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
        })
        .is_some_and(|p| std::fs::metadata(p).is_err())
}

/// `text` as [`Settings`] and as a table, both from this one text.
/// The table is what an edit changes, so a text only one of the two accepts is refused.
fn parse_settings(text: &str, path: &Path) -> Result<(Settings, toml::Table), SettingsError> {
    let settings: Settings = parse_toml(text, path)?;
    let table: toml::Table = parse_toml(text, path)?;
    check_saves_faithfully(text, &table, path)?;
    Ok((settings, table))
}

/// The key the TOML parser uses internally to carry a date. Written by hand, it turns the table
/// around it into a date and drops that table's other keys.
const TOML_DATETIME_KEY: &str = "$__toml_private_datetime";

/// Refuses a text an edit could not write back as it reads: one holding [`TOML_DATETIME_KEY`],
/// or one whose table renders to TOML that does not parse (keys nested too deep for a header).
fn check_saves_faithfully(
    text: &str,
    table: &toml::Table,
    path: &Path,
) -> Result<(), SettingsError> {
    let invalid = |reason: &str| SettingsError::Invalid {
        path: path.to_owned(),
        reason: reason.to_owned(),
    };
    let parsed = toml::de::DeTable::parse(text).map_err(|_| invalid("it cannot be parsed"))?;
    if table_has_datetime_key(parsed.get_ref()) {
        return Err(invalid("it uses a key reserved by the TOML parser"));
    }
    let nested_too_deep = || invalid("its keys are nested too deeply to save");
    let rendered = toml::to_string_pretty(table).map_err(|_| nested_too_deep())?;
    toml::from_str::<toml::Table>(&rendered).map_err(|_| nested_too_deep())?;
    Ok(())
}

fn table_has_datetime_key(table: &toml::de::DeTable<'_>) -> bool {
    table.iter().any(|(key, value)| {
        key.get_ref().as_ref() == TOML_DATETIME_KEY || value_has_datetime_key(value.get_ref())
    })
}

fn value_has_datetime_key(value: &toml::de::DeValue<'_>) -> bool {
    match value {
        toml::de::DeValue::Table(table) => table_has_datetime_key(table),
        toml::de::DeValue::Array(items) => items
            .iter()
            .any(|item| value_has_datetime_key(item.get_ref())),
        _ => false,
    }
}

fn parse_toml<T: for<'de> Deserialize<'de>>(text: &str, path: &Path) -> Result<T, SettingsError> {
    toml::from_str(text).map_err(|source| SettingsError::Parse {
        path: path.to_owned(),
        source,
    })
}

/// What a save does when the file is a symlink whose target is missing.
#[derive(Clone, Copy, PartialEq)]
enum DanglingLink {
    /// Fail and leave the link, which still says where the file lives.
    Keep,
    /// Put a regular file in its place: losing the link costs less than losing the save.
    Replace,
}

/// [`write_atomic`] for another of Flint's own files: owner-only, replacing a dangling link.
pub(crate) fn write_private_atomic(path: &Path, text: &str) -> Result<(), SettingsError> {
    write_atomic(path, text, DanglingLink::Replace)
}

/// The cross-process lock of a save of `path`, held until dropped, so that a read, change and
/// write of one of Flint's files loses nothing another Flint saves.
pub(crate) fn lock_file(path: &Path) -> io::Result<impl Sized + use<>> {
    SaveLock::take_with(path, SAVE_LOCK_WAIT, try_flock)
}

/// Writes through a temporary file and a rename, so a reader (another Flint, or the settings file
/// watch) never sees a half-written file.
fn write_atomic(path: &Path, text: &str, dangling: DanglingLink) -> Result<(), SettingsError> {
    let err = |source| SettingsError::Write {
        path: path.to_owned(),
        source,
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(err)?;
    }
    // Write through a symlink (for example a dotfiles checkout) instead of replacing the link.
    let path = &match std::fs::canonicalize(path) {
        Ok(resolved) => resolved,
        Err(_)
            if dangling == DanglingLink::Replace
                || path
                    .symlink_metadata()
                    .is_err_and(|e| e.kind() == io::ErrorKind::NotFound) =>
        {
            path.to_owned()
        }
        Err(source) => return Err(err(source)),
    };
    let tmp = path.with_extension(format!("toml.tmp-{}", std::process::id()));
    write_owner_only(&tmp, text).map_err(err)?;
    std::fs::rename(&tmp, path).map_err(err)
}

/// Writes `text` to a new file at `path` that only its owner can read: `settings.toml` can hold
/// a proxy's password.
fn write_owner_only(path: &Path, text: &str) -> io::Result<()> {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    // A leftover file of the same name keeps its mode: set it.
    #[cfg(unix)]
    file.set_permissions(
        <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o600),
    )?;
    file.write_all(text.as_bytes())
}

pub(crate) fn expand_tilde(path: &Path, home: Option<&Path>) -> PathBuf {
    match (path.strip_prefix("~"), home) {
        (Ok(rest), Some(home)) => home.join(rest),
        _ => path.to_owned(),
    }
}

#[cfg(test)]
mod save_lock_tests {
    use super::*;
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc;

    const CHILD_DIR: &str = "FLINT_TEST_SAVE_LOCK_DIR";
    const CHILD_ROLE: &str = "FLINT_TEST_SAVE_LOCK_ROLE";
    const EDITS: usize = 30;
    const HELD_MARKER: &str = "held";

    /// Not a test of its own: what [`spawn_child`] runs in another process.
    #[test]
    fn child_process() {
        let (Some(dir), Ok(role)) = (std::env::var_os(CHILD_DIR), std::env::var(CHILD_ROLE)) else {
            return;
        };
        let dir = PathBuf::from(dir);
        if role == "hold" {
            let _lock = SaveLock::take(&dir.join(SETTINGS_FILE), Duration::from_secs(10)).unwrap();
            std::fs::write(dir.join(HELD_MARKER), "").unwrap();
            std::thread::sleep(Duration::from_secs(60));
        } else {
            for i in 0..EDITS {
                let name = format!("{role}{i}");
                set_cluster_name(&dir, &name, Some(&name)).unwrap();
            }
        }
    }

    fn spawn_child(dir: &Path, role: &str) -> Child {
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "settings::save_lock_tests::child_process"])
            .env(CHILD_DIR, dir)
            .env(CHILD_ROLE, role)
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    }

    #[test]
    fn two_processes_saving_at_once_lose_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let children = ["a", "b"].map(|role| spawn_child(dir.path(), role));
        for mut child in children {
            assert!(child.wait().unwrap().success());
        }
        let saved = load_settings(dir.path()).unwrap();
        for role in ["a", "b"] {
            for i in 0..EDITS {
                let name = format!("{role}{i}");
                assert_eq!(saved.cluster_names.get(&name), Some(&name));
            }
        }
    }

    #[test]
    fn a_stale_save_does_not_undo_a_revocation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        set_trusted(path, "dev", Some("https://dev")).unwrap();
        let (read_tx, read_rx) = mpsc::channel();
        let (finish_tx, finish_rx) = mpsc::channel::<()>();
        std::thread::scope(|scope| {
            // Dropped if an assertion below fails, so the stale save cannot wait forever.
            let finish_tx = finish_tx;
            let stale = scope.spawn(move || {
                edit_settings(path, move |table, _| {
                    read_tx.send(()).unwrap();
                    finish_rx.recv().unwrap();
                    table.insert("appearance".into(), "dark".into());
                    Ok(())
                })
            });
            read_rx.recv().unwrap();
            let revoke = scope.spawn(move || set_trusted(path, "dev", None));
            std::thread::sleep(Duration::from_millis(100));
            assert!(!revoke.is_finished(), "the revocation waits for the save");
            finish_tx.send(()).unwrap();
            stale.join().unwrap().unwrap();
            revoke.join().unwrap().unwrap();
        });
        let saved = load_settings(path).unwrap();
        assert!(saved.trusted_clusters.is_empty(), "still revoked");
        assert_eq!(saved.appearance, Appearance::Dark, "both edits kept");
    }

    #[test]
    fn a_held_lock_fails_the_save_within_the_wait() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SETTINGS_FILE);
        std::fs::write(&path, "appearance = \"light\"\n").unwrap();
        let held = SaveLock::take(&path, Duration::ZERO).unwrap();

        let started = Instant::now();
        let error = set_appearance(dir.path(), Appearance::Dark).unwrap_err();
        let waited = started.elapsed();
        assert!(waited >= SAVE_LOCK_WAIT && waited < SAVE_LOCK_WAIT * 5);
        let SettingsError::Write { source, .. } = &error else {
            panic!("expected a write error, got {error:?}");
        };
        assert_eq!(source.kind(), io::ErrorKind::TimedOut);
        assert!(error.to_string().contains("another Flint"));
        assert_eq!(
            load_settings(dir.path()).unwrap().appearance,
            Appearance::Light
        );

        drop(held);
        set_appearance(dir.path(), Appearance::Dark).unwrap();
    }

    #[test]
    fn a_crashed_holder_does_not_block_saves() {
        let dir = tempfile::tempdir().unwrap();
        let mut holder = spawn_child(dir.path(), "hold");
        let deadline = Instant::now() + Duration::from_secs(30);
        while !dir.path().join(HELD_MARKER).exists() {
            assert!(Instant::now() < deadline, "the holder never took the lock");
            std::thread::sleep(Duration::from_millis(5));
        }
        let path = dir.path().join(SETTINGS_FILE);
        assert!(SaveLock::take(&path, Duration::ZERO).is_err(), "it is held");

        holder.kill().unwrap();
        holder.wait().unwrap();
        set_appearance(dir.path(), Appearance::Dark).unwrap();
    }

    #[test]
    fn a_lock_path_that_is_not_a_file_fails_without_hanging() {
        use std::os::unix::ffi::OsStrExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SETTINGS_FILE);
        let fifo = std::ffi::CString::new(save_lock_path(&path).as_os_str().as_bytes()).unwrap();
        // SAFETY: `fifo` is a valid NUL-terminated path for the duration of the call.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert!(matches!(
            set_appearance(dir.path(), Appearance::Dark),
            Err(SettingsError::Write { .. })
        ));
        assert!(!path.exists());
    }

    #[test]
    fn a_lock_file_replaced_during_the_wait_is_not_trusted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SETTINGS_FILE);
        let held = SaveLock::take(&path, Duration::ZERO).unwrap();
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| SaveLock::take(&path, Duration::from_secs(10)));
            std::thread::sleep(Duration::from_millis(100));
            let sidecar = save_lock_path(&save_target(&path));
            std::fs::remove_file(&sidecar).unwrap();
            std::fs::write(&sidecar, "").unwrap();
            drop(held);
            let lock = waiter.join().unwrap().unwrap();
            assert!(lock.is_current(&path).unwrap(), "on the new lock file");
            assert!(SaveLock::take(&path, Duration::ZERO).is_err(), "held");
        });
    }

    #[test]
    fn a_link_retargeted_during_the_wait_locks_the_new_target() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let (old, new) = (root.join("old.toml"), root.join("new.toml"));
        std::fs::write(&old, "appearance = \"light\"\n").unwrap();
        std::fs::write(&new, "appearance = \"dark\"\n").unwrap();
        let link = root.join(SETTINGS_FILE);
        std::os::unix::fs::symlink(&old, &link).unwrap();
        let held = SaveLock::take(&link, Duration::ZERO).unwrap();
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| SaveLock::take(&link, Duration::from_secs(10)));
            std::thread::sleep(Duration::from_millis(100));
            std::fs::remove_file(&link).unwrap();
            std::os::unix::fs::symlink(&new, &link).unwrap();
            drop(held);
            assert_eq!(waiter.join().unwrap().unwrap().target, new);
        });
    }

    #[test]
    fn a_link_retargeted_under_the_lock_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let (old, new) = (root.join("old.toml"), root.join("new.toml"));
        let (old_text, new_text) = ("appearance = \"light\"\n", "appearance = \"system\"\n");
        std::fs::write(&old, old_text).unwrap();
        std::fs::write(&new, new_text).unwrap();
        let link = root.join(SETTINGS_FILE);
        std::os::unix::fs::symlink(&old, &link).unwrap();
        let lock = lock_for_save(&link, try_flock).unwrap();
        let result = edit_locked(&link, &lock, |table, _| {
            std::fs::remove_file(&link).unwrap();
            std::os::unix::fs::symlink(&new, &link).unwrap();
            table.insert("appearance".into(), "dark".into());
            Ok(true)
        });
        assert!(matches!(result, Err(SettingsError::Write { .. })));
        assert_eq!(std::fs::read_to_string(&old).unwrap(), old_text);
        assert_eq!(std::fs::read_to_string(&new).unwrap(), new_text);
    }

    #[test]
    fn an_edit_that_needs_a_lock_is_refused_without_one() {
        let dir = tempfile::tempdir().unwrap();
        let result = edit_settings_locked_with(
            dir.path(),
            |_| Err(io::Error::from_raw_os_error(libc::ENOLCK)),
            |table, _| {
                table.insert("protect_local_clusters".into(), true.into());
                Ok(true)
            },
        );
        assert!(matches!(result, Err(SettingsError::Write { .. })));
        assert!(!dir.path().join(SETTINGS_FILE).exists(), "nothing written");
    }

    #[test]
    fn a_filesystem_without_locks_still_saves_a_revocation() {
        fn unsupported(code: i32) -> io::Result<()> {
            Err(io::Error::from_raw_os_error(code))
        }
        let attempts: [TryLock; 3] = [
            |_| unsupported(libc::ENOLCK),
            |_| unsupported(libc::ENOTSUP),
            |_| unsupported(libc::EOPNOTSUPP),
        ];
        for try_lock in attempts {
            let dir = tempfile::tempdir().unwrap();
            set_trusted(dir.path(), "dev", Some("https://dev")).unwrap();
            let path = dir.path().join(SETTINGS_FILE);
            let lock = lock_for_save(&path, try_lock).unwrap();
            assert!(lock.file.is_none());
            edit_locked(&path, &lock, |table, _| {
                table.remove("trusted_clusters");
                Ok(true)
            })
            .unwrap();
            assert!(
                load_settings(dir.path())
                    .unwrap()
                    .trusted_clusters
                    .is_empty()
            );
        }
    }

    #[test]
    fn any_other_lock_error_fails_the_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SETTINGS_FILE);
        let failed = lock_for_save(&path, |_| Err(io::Error::from_raw_os_error(libc::EIO)));
        assert!(matches!(failed, Err(SettingsError::Write { .. })));
    }

    #[test]
    fn a_dangling_config_dir_stays_a_read_error() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("config");
        std::os::unix::fs::symlink(dir.path().join("gone"), &link).unwrap();
        assert!(matches!(
            set_appearance(&link, Appearance::Dark),
            Err(SettingsError::Read { .. })
        ));
        assert!(!dir.path().join("gone").exists());
    }
}

#[cfg(test)]
mod cluster_tag_tests {
    use super::*;

    const A: &str = "https://a.example:6443";
    const B: &str = "https://b.example:6443";

    fn load(dir: &Path, text: &str) -> Settings {
        std::fs::write(dir.join(SETTINGS_FILE), text).unwrap();
        load_settings(dir).unwrap()
    }

    // covers UP-83: an unknown colour or a malformed entry is no tag; its neighbours and every
    // other setting still load.
    #[test]
    fn an_unreadable_tag_is_no_tag_and_other_settings_survive() {
        let dir = tempfile::tempdir().unwrap();
        let settings = load(
            dir.path(),
            r#"
            protect_local_clusters = true
            cluster_tags = [
                { context = "new", server = "https://a.example:6443", tag = "ultraviolet" },
                { context = "no-server", tag = "red" },
                "not a table",
                { context = "good", server = "https://a.example:6443", tag = "teal" },
            ]
            [[trusted_clusters]]
            context = "good"
            server = "https://a.example:6443"
            "#,
        );
        assert!(settings.protect_local_clusters);
        assert!(settings.trust("good", Some(A)).is_trusted());
        assert_eq!(settings.cluster_tag("new", Some(A)), None);
        assert_eq!(settings.cluster_tag("no-server", Some(A)), None);
        assert_eq!(
            settings.cluster_tag("good", Some(A)),
            Some(ClusterTag::Teal)
        );
    }

    // covers UP-83
    #[test]
    fn cluster_tags_of_the_wrong_type_load_as_none() {
        let dir = tempfile::tempdir().unwrap();
        let settings = load(dir.path(), "cluster_tags = 3\nappearance = \"dark\"\n");
        assert!(settings.cluster_tags.is_empty());
        assert_eq!(settings.appearance, Appearance::Dark);
        let written = set_cluster_tag(dir.path(), "a", A, Some(ClusterTag::Red)).unwrap();
        assert_eq!(written.cluster_tag("a", Some(A)), Some(ClusterTag::Red));
        assert_eq!(written.appearance, Appearance::Dark);
    }

    // covers UP-83: a colour chosen for one server never shows on another, and shows again when
    // the context points back.
    #[test]
    fn a_tag_follows_the_server_not_the_context_name() {
        let dir = tempfile::tempdir().unwrap();
        let tagged = set_cluster_tag(dir.path(), "ctx", A, Some(ClusterTag::Red)).unwrap();
        assert_eq!(tagged.cluster_tag("ctx", Some(A)), Some(ClusterTag::Red));
        assert_eq!(
            tagged.cluster_tag("ctx", Some("https://a.example:6443/")),
            Some(ClusterTag::Red),
            "a trailing slash is the same server"
        );
        assert_eq!(tagged.cluster_tag("ctx", Some(B)), None, "re-pointed");
        assert_eq!(tagged.cluster_tag("ctx", None), None, "no server");
        assert_eq!(tagged.cluster_tag("other", Some(A)), None);

        // A colour for the new server leaves the old one's for the way back.
        let both = set_cluster_tag(dir.path(), "ctx", B, Some(ClusterTag::Blue)).unwrap();
        assert_eq!(both.cluster_tag("ctx", Some(B)), Some(ClusterTag::Blue));
        assert_eq!(both.cluster_tag("ctx", Some(A)), Some(ClusterTag::Red));

        let cleared = set_cluster_tag(dir.path(), "ctx", B, None).unwrap();
        assert_eq!(cleared.cluster_tag("ctx", Some(B)), None);
        assert_eq!(cleared.cluster_tag("ctx", Some(A)), Some(ClusterTag::Red));
    }

    // covers UP-83: changing one tag keeps an entry from a newer version, and the rest of the file.
    #[test]
    fn writing_a_tag_keeps_what_it_cannot_read() {
        let dir = tempfile::tempdir().unwrap();
        load(
            dir.path(),
            r#"
            future_key = 1
            cluster_tags = [
                { context = "new", server = "https://a.example:6443", tag = "ultraviolet" },
            ]
            "#,
        );
        set_cluster_tag(dir.path(), "ctx", A, Some(ClusterTag::Green)).unwrap();
        let text = std::fs::read_to_string(dir.path().join(SETTINGS_FILE)).unwrap();
        assert!(text.contains("ultraviolet"), "{text}");
        assert!(text.contains("future_key"), "{text}");
        let settings = load_settings(dir.path()).unwrap();
        assert_eq!(
            settings.cluster_tag("ctx", Some(A)),
            Some(ClusterTag::Green)
        );

        set_cluster_tag(dir.path(), "new", A, Some(ClusterTag::Blue)).unwrap();
        let text = std::fs::read_to_string(dir.path().join(SETTINGS_FILE)).unwrap();
        assert!(
            !text.contains("ultraviolet"),
            "replaced by the choice: {text}"
        );
    }

    // covers UP-83: the last tag removed leaves no empty key behind.
    #[test]
    fn clearing_the_last_tag_removes_the_key() {
        let dir = tempfile::tempdir().unwrap();
        set_cluster_tag(dir.path(), "ctx", A, Some(ClusterTag::Green)).unwrap();
        set_cluster_tag(dir.path(), "ctx", A, None).unwrap();
        let text = std::fs::read_to_string(dir.path().join(SETTINGS_FILE)).unwrap();
        assert!(!text.contains("cluster_tags"), "{text}");
    }

    // covers UP-83: clearing a tag that is not there leaves the file as it is, or absent.
    #[test]
    fn clearing_no_tag_does_not_touch_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SETTINGS_FILE);
        set_cluster_tag(dir.path(), "ctx", A, None).unwrap();
        assert!(!path.exists(), "no file is created");

        let text = "# kept by hand\nappearance = \"dark\"\n";
        std::fs::write(&path, text).unwrap();
        let settings = set_cluster_tag(dir.path(), "ctx", A, None).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        assert_eq!(settings.appearance, Appearance::Dark);
    }

    #[test]
    fn cluster_tags_is_a_known_key() {
        let table: toml::Table = toml::from_str("cluster_tags = []").unwrap();
        assert!(misspelled_keys(&table).is_empty());
    }
}

#[cfg(test)]
mod threshold_settings_tests {
    use super::*;
    use crate::thresholds::ThresholdMetric::{CpuPercent, MemoryPercent, WarningEventsLastHour};

    const A: &str = "https://a.example:6443";
    const B: &str = "https://b.example:6443";

    fn write(dir: &Path, text: &str) {
        std::fs::write(dir.join(SETTINGS_FILE), text).unwrap();
    }

    fn read(dir: &Path) -> String {
        std::fs::read_to_string(dir.join(SETTINGS_FILE)).unwrap()
    }

    // covers UP-67: a file from before thresholds loads with the defaults, and an unrelated save
    // adds no thresholds key and keeps what it held.
    #[test]
    fn a_file_without_thresholds_loads_and_saves_unchanged_in_meaning() {
        let dir = tempfile::tempdir().unwrap();
        let text = r#"
            appearance = "dark"
            protect_local_clusters = true
            watch_mode = "on_view"
            future_key = 1
            [cluster_watch_mode]
            prod = "all"
            [[trusted_clusters]]
            context = "prod"
            server = "https://a.example:6443"
        "#;
        write(dir.path(), text);
        let before = load_settings(dir.path()).unwrap();
        assert_eq!(before.thresholds, ThresholdSettings::default());
        assert_eq!(
            before.thresholds_for("prod", Some(A)),
            Thresholds::default()
        );

        let saved = set_appearance(dir.path(), Appearance::Dark).unwrap();
        assert_eq!(saved, before);
        let written = read(dir.path());
        assert!(!written.contains("thresholds"), "{written}");
        assert!(written.contains("future_key"), "{written}");
        assert_eq!(load_settings(dir.path()).unwrap(), before);
    }

    // covers UP-67: an override replaces only what it sets, and stays with its server.
    #[test]
    fn an_override_is_bound_to_the_context_and_server() {
        let dir = tempfile::tempdir().unwrap();
        set_threshold(dir.path(), None, CpuPercent, Some(80)).unwrap();
        let pin = ClusterPin::new("ctx", A);
        let settings = set_threshold(dir.path(), Some(&pin), MemoryPercent, Some(60)).unwrap();

        let here = settings.thresholds_for("ctx", Some("https://a.example:6443/"));
        assert_eq!(here.get(MemoryPercent), 60);
        assert_eq!(here.get(CpuPercent), 80, "from the global value");
        assert_eq!(here.get(WarningEventsLastHour), 10, "from the default");
        for (context, server) in [("ctx", Some(B)), ("ctx", None), ("other", Some(A))] {
            let elsewhere = settings.thresholds_for(context, server);
            assert_eq!(elsewhere.get(MemoryPercent), 90, "{context} {server:?}");
            assert_eq!(elsewhere.get(CpuPercent), 80, "{context} {server:?}");
        }
        assert_eq!(load_settings(dir.path()).unwrap(), settings);
    }

    // covers UP-67: a bad section loses only itself, is reported, and survives an unrelated save.
    #[test]
    fn invalid_thresholds_fall_back_and_keep_the_rest_of_the_file() {
        let dir = tempfile::tempdir().unwrap();
        for section in [
            "thresholds = 3",
            "[thresholds]\ncpu_percent = 500",
            "[thresholds]\nclusters = 3",
            "[thresholds.clusters.prod]\ncpu_percent = 50",
            "[[thresholds.clusters]]\ncontext = \"no-server\"\ncpu_percent = 50",
        ] {
            write(
                dir.path(),
                &format!("appearance = \"dark\"\nprotect_local_clusters = true\n{section}\n"),
            );
            let settings = load_settings(dir.path()).unwrap();
            assert_eq!(settings.appearance, Appearance::Dark, "{section}");
            assert!(settings.protect_local_clusters, "{section}");
            assert_eq!(
                settings.thresholds_for("no-server", Some(A)),
                Thresholds::default(),
                "{section}"
            );
            set_appearance(dir.path(), Appearance::Light).unwrap();
            let kept: toml::Table = toml::from_str(&read(dir.path())).unwrap();
            let original: toml::Table = toml::from_str(&format!("{section}\n")).unwrap();
            assert_eq!(
                kept.get("thresholds"),
                original.get("thresholds"),
                "{section}"
            );
        }
    }

    // covers UP-67: a refused write changes nothing, and a section of the wrong shape is not
    // replaced.
    #[test]
    fn a_refused_write_leaves_the_file_as_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let pin = ClusterPin::new("ctx", A);
        for (text, cluster, value) in [
            ("appearance = \"dark\"\n", None, Some(101)),
            ("thresholds = 3\n", None, Some(80)),
            ("[thresholds]\nclusters = 3\n", Some(&pin), Some(80)),
            ("[thresholds]\nclusters = 3\n", Some(&pin), None),
        ] {
            write(dir.path(), text);
            let error = set_threshold(dir.path(), cluster, CpuPercent, value).unwrap_err();
            assert!(matches!(error, SettingsError::Invalid { .. }), "{text}");
            assert_eq!(read(dir.path()), text);
        }
        let blank = ClusterPin::new("ctx", " ");
        write(dir.path(), "appearance = \"dark\"\n");
        assert!(set_threshold(dir.path(), Some(&blank), CpuPercent, Some(80)).is_err());
    }

    // covers UP-67: clearing leaves no empty section, keeps a newer version's keys, and a
    // repeated entry cannot bring the value back.
    #[test]
    fn clearing_removes_only_what_it_set() {
        let dir = tempfile::tempdir().unwrap();
        let pin = ClusterPin::new("ctx", A);
        set_threshold(dir.path(), Some(&pin), CpuPercent, Some(50)).unwrap();
        set_threshold(dir.path(), Some(&pin), CpuPercent, None).unwrap();
        assert!(!read(dir.path()).contains("thresholds"));

        write(
            dir.path(),
            r#"
            [thresholds]
            future_metric = 1
            [[thresholds.clusters]]
            context = "ctx"
            server = "https://a.example:6443"
            cpu_percent = 50
            future_field = 2
            [[thresholds.clusters]]
            context = "ctx"
            server = "https://a.example:6443/"
            cpu_percent = 40
            "#,
        );
        let settings = set_threshold(dir.path(), Some(&pin), CpuPercent, None).unwrap();
        assert_eq!(settings.thresholds_for("ctx", Some(A)).get(CpuPercent), 90);
        let written = read(dir.path());
        assert!(written.contains("future_metric"), "{written}");
        assert!(written.contains("future_field"), "{written}");
    }

    // covers UP-67
    #[test]
    fn clearing_what_is_not_set_does_not_touch_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SETTINGS_FILE);
        let pin = ClusterPin::new("ctx", A);
        set_threshold(dir.path(), Some(&pin), CpuPercent, None).unwrap();
        assert!(!path.exists(), "no file is created");

        let text = "# kept by hand\n[thresholds]\ncpu_percent = 80\n";
        write(dir.path(), text);
        set_threshold(dir.path(), Some(&pin), CpuPercent, None).unwrap();
        set_threshold(dir.path(), None, MemoryPercent, None).unwrap();
        assert_eq!(read(dir.path()), text);
    }

    #[test]
    fn thresholds_is_a_known_key() {
        let table: toml::Table = toml::from_str("threshold = 3").unwrap();
        assert_eq!(
            misspelled_keys(&table),
            [("threshold".to_owned(), thresholds::SECTION_KEY)],
        );
        let table: toml::Table = toml::from_str("thresholds = 3").unwrap();
        assert!(misspelled_keys(&table).is_empty());
    }

    // covers UP-67
    #[test]
    fn a_threshold_value_a_table_refuses_makes_the_file_unreadable_for_load_and_edit() {
        let pins = format!(
            "protect_local_clusters = false\n\
             trusted_clusters = [{{ context = \"t\", server = \"{A}\" }}]\n\
             [[ai_exposed_clusters]]\ncontext = \"x\"\nserver = \"{A}\"\n"
        );
        let entry = format!("context = \"prod\"\nserver = \"{A}\"\n");
        for section in [
            "[thresholds]\ncpu_percent = 9223372036854775808\n".to_owned(),
            format!("[[thresholds.clusters]]\n{entry}cpu_percent = 18446744073709551615\n"),
            "[thresholds]\n\"$__toml_private_datetime\" = 1\n".to_owned(),
            format!("[[thresholds.clusters]]\n\"$__toml_private_datetime\" = 1\n{entry}"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let text = format!("{pins}{section}");
            write(dir.path(), &text);

            assert!(
                matches!(load_settings(dir.path()), Err(SettingsError::Parse { .. })),
                "{section}"
            );
            let (loaded, reason) = load_settings_or_fallback(dir.path());
            assert!(reason.is_some(), "{section}");
            assert!(loaded.trusted_clusters.is_empty());
            assert!(loaded.protect_local_clusters);

            assert!(set_trusted(dir.path(), "t", None).is_err());
            assert!(set_trusted(dir.path(), "new", Some(B)).is_err());
            assert_eq!(read(dir.path()), text, "the file is left as it is");
        }
    }

    // covers UP-67: a file that loads but could not be written back, or that a save would
    // rewrite into something else, takes the unreadable path with its pins out of effect.
    #[test]
    fn a_file_a_save_cannot_reproduce_is_unreadable() {
        let pins = format!(
            "protect_local_clusters = false\n\
             trusted_clusters = [{{ context = \"t\", server = \"{A}\" }}]\n\
             [[ai_exposed_clusters]]\ncontext = \"x\"\nserver = \"{A}\"\n"
        );
        let deep = format!("cpu_percent{} = {{}}", ".a".repeat(79));
        for section in [
            format!("[thresholds]\n{deep}\n"),
            "[thresholds]\ncpu_percent = 80\n\"$__toml_private_datetime\" = \"2026-11-22\"\n"
                .to_owned(),
            "[future]\nkept = 1\n\"\\u0024__toml_private_datetime\" = \"2026-11-22\"\n".to_owned(),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let text = format!("{pins}{section}");
            write(dir.path(), &text);

            let (loaded, reason) = load_settings_or_fallback(dir.path());
            assert!(reason.is_some(), "{section}");
            assert!(loaded.trusted_clusters.is_empty(), "{section}");
            assert!(loaded.protect_local_clusters, "{section}");
            assert!(set_appearance(dir.path(), Appearance::Dark).is_err());
            assert_eq!(read(dir.path()), text, "the file is left as it is");
        }
    }

    // covers UP-67: a binding must be a string; a date is not the context of that name.
    #[test]
    fn a_date_is_not_a_cluster_binding() {
        let dir = tempfile::tempdir().unwrap();
        for binding in [
            format!("context = 2026-11-22\nserver = \"{A}\""),
            "context = \"2026-11-22\"\nserver = 2026-11-22".to_owned(),
        ] {
            write(
                dir.path(),
                &format!("[[thresholds.clusters]]\n{binding}\ncpu_percent = 50\n"),
            );
            let settings = load_settings(dir.path()).unwrap();
            assert!(settings.thresholds.clusters.is_empty(), "{binding}");
            for server in [A, "2026-11-22"] {
                let found = settings.thresholds_for("2026-11-22", Some(server));
                assert_eq!(found.get(CpuPercent), 90, "{binding}");
            }
        }
    }

    // covers UP-67: a value that is ignored is reported in the log, by key and without its value.
    #[test]
    fn an_ignored_threshold_is_logged() {
        // Other settings tests reach this same callsite without a subscriber. Isolate the
        // tracing registry so they cannot cache disabled interest for the warning.
        const CHILD: &str = "FLINT_TEST_IGNORED_THRESHOLD_LOG_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let (_, module) = module_path!().split_once("::").unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    &format!("{module}::an_ignored_threshold_is_logged"),
                    "--exact",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{stdout}\n{stderr}");
            assert!(
                stdout.contains("1 passed"),
                "the child ran no test: {stdout}"
            );
            return;
        }

        #[derive(Clone, Default)]
        struct Log(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl io::Write for Log {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "[thresholds]\ncpu_percent = 500\n");
        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .without_time()
            .finish();
        tracing::subscriber::set_global_default(subscriber).unwrap();
        load_settings(dir.path()).unwrap();
        let logged = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        assert!(logged.contains("cpu_percent"), "{logged}");
        assert!(!logged.contains("500"), "{logged}");
    }

    // covers UP-67: saving and clearing a threshold keeps trust, protection and keys this version
    // does not read (here the retired `ai_exposed_clusters`).
    #[test]
    fn a_threshold_edit_keeps_trust_and_unknown_keys() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            &format!(
                "protect_local_clusters = false\n\
                 trusted_clusters = [{{ context = \"t\", server = \"{A}\" }}]\n\
                 [[ai_exposed_clusters]]\ncontext = \"x\"\nserver = \"{A}\"\n\
                 namespaces = [\"apps\"]\n"
            ),
        );
        let before = load_settings(dir.path()).unwrap();
        assert_eq!(before.trusted_clusters.len(), 1);
        let pin = ClusterPin::new("x", A);
        for (cluster, value) in [
            (None, Some(80)),
            (Some(&pin), Some(60)),
            (Some(&pin), None),
            (None, None),
        ] {
            let saved = set_threshold(dir.path(), cluster, CpuPercent, value).unwrap();
            let raw = std::fs::read_to_string(dir.path().join(SETTINGS_FILE)).unwrap();
            assert!(raw.contains("ai_exposed_clusters"), "{raw}");
            assert_eq!(saved.trusted_clusters, before.trusted_clusters);
            assert_eq!(saved.protect_local_clusters, before.protect_local_clusters);
            assert_eq!(load_settings(dir.path()).unwrap(), saved);
        }
    }
}

#[cfg(test)]
mod safe_reason_tests {
    use super::*;

    fn reason(dir: &Path, text: &str) -> String {
        std::fs::write(dir.join(SETTINGS_FILE), text).unwrap();
        load_settings(dir).unwrap_err().safe_reason()
    }

    // covers UP-12: a value in a type error is not quoted.
    #[test]
    fn a_wrong_type_quotes_no_value() {
        let dir = tempfile::tempdir().unwrap();
        let text = reason(dir.path(), "path = [\"SECRETVALUE\"]\n");
        assert!(text.starts_with("invalid TOML at line"), "{text}");
        assert!(!text.contains("SECRETVALUE"), "{text}");
    }

    // covers UP-12: the reason comes first, so a long path cannot cut it off.
    #[test]
    fn a_long_path_keeps_the_reason() {
        let dir = tempfile::tempdir().unwrap();
        let long = dir.path().join("d".repeat(200)).join("e".repeat(200));
        std::fs::create_dir_all(&long).unwrap();
        let text = reason(&long, "\npath = 1\n");
        assert!(text.starts_with("invalid TOML at line 2"), "{text}");
        assert!(text.chars().count() <= 201, "{text}");
    }

    #[test]
    fn coverage_loss_alerts_wait_at_least_a_minute() {
        let grace = |seconds| {
            Settings {
                coverage_loss_after_seconds: seconds,
                ..Settings::default()
            }
            .coverage_loss_after()
        };
        assert_eq!(grace(None), None);
        for seconds in [0, 1, 59, 60] {
            assert_eq!(
                grace(Some(seconds)),
                Some(jiff::SignedDuration::from_secs(60))
            );
        }
        assert_eq!(grace(Some(900)), Some(jiff::SignedDuration::from_secs(900)));
    }

    #[test]
    fn a_key_that_looks_like_a_credential_is_not_named() {
        assert_eq!(
            unknown_field("unknown field `namespace`, expected"),
            Some("namespace")
        );
        for message in [
            "unknown field `AKIAIOSFODNN7EXAMPLE`, expected",
            "unknown field `a b`, expected",
            "unknown field `namespaces``, expected",
            "invalid type: string `namespace`",
        ] {
            assert_eq!(unknown_field(message), None, "{message}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // covers UP-09
    #[test]
    fn defaults_when_file_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let settings = load_settings(dir.path()).unwrap();
        assert_eq!(settings, Settings::default());
        assert!(settings.kubeconfig_paths.is_empty());
        assert_eq!(settings.path, None);
        assert_eq!(settings.watch_mode, WatchMode::All);
        assert_eq!(settings.appearance, Appearance::System);
        assert_eq!(load_state(dir.path()).unwrap(), State::default());
    }

    #[test]
    fn recording_retention_defaults_to_a_week_500_mb_and_2_gb() {
        let settings: Settings = toml::from_str("").unwrap();
        assert_eq!(
            settings.recording_retention(),
            crate::recordings::Retention::default()
        );
        let text = "[recordings]\ndays = 3\nrecording_mb = 0\ntotal_mb = 999999999\n";
        let set: Settings = toml::from_str(text).unwrap();
        let retention = set.recording_retention();
        assert_eq!(retention.max_age, Duration::from_secs(3 * 24 * 60 * 60));
        assert_eq!(
            retention.max_recording_bytes,
            10 * 1000 * 1000,
            "kept within range"
        );
        assert_eq!(retention.max_total_bytes, 100_000 * 1000 * 1000);
        assert!(
            !toml::to_string(&settings).unwrap().contains("recordings"),
            "defaults are not written"
        );
    }

    #[test]
    fn empty_file_gives_defaults() {
        let settings: Settings = toml::from_str("").unwrap();
        assert_eq!(settings, Settings::default());
        assert_eq!(settings.log_buffer_lines, DEFAULT_LOG_BUFFER_LINES);
        assert_eq!(settings.log_buffer_limit(), 100_000);
    }

    // covers UP-40
    #[test]
    fn log_buffer_lines_is_typed_bounded_and_written() {
        let settings: Settings = toml::from_str("log_buffer_lines = 5000").unwrap();
        assert_eq!(settings.log_buffer_limit(), 5000);
        let tiny: Settings = toml::from_str("log_buffer_lines = 3").unwrap();
        assert_eq!(tiny.log_buffer_limit(), 1_000);
        let huge: Settings = toml::from_str("log_buffer_lines = 4000000000").unwrap();
        assert_eq!(huge.log_buffer_limit(), 1_000_000);
        assert!(toml::from_str::<Settings>("log_buffer_lines = \"lots\"").is_err());
        assert!(toml::from_str::<Settings>("log_buffer_lines = -1").is_err());

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(SETTINGS_FILE), "watch_mode = \"on_view\"\n").unwrap();
        let written = set_log_buffer_lines(dir.path(), 20_000).unwrap();
        assert_eq!(written.log_buffer_lines, 20_000);
        assert_eq!(written.watch_mode, WatchMode::OnView);
        assert_eq!(load_settings(dir.path()).unwrap(), written);
    }

    // covers UP-42
    #[test]
    fn log_total_mib_is_typed_and_bounded() {
        assert_eq!(Settings::default().log_total_bytes(), 512 * 1024 * 1024);
        let mib = |text: &str| toml::from_str::<Settings>(text).unwrap().log_total_bytes();
        assert_eq!(mib("log_total_mib = 1024"), 1024 * 1024 * 1024);
        assert_eq!(mib("log_total_mib = 1"), 64 * 1024 * 1024);
        assert_eq!(mib("log_total_mib = 99999999"), 16_384 * 1024 * 1024);
        assert!(toml::from_str::<Settings>("log_total_mib = \"lots\"").is_err());
        // Never below one tab's own cap.
        assert_eq!(
            mib("log_buffer_mib = 1024\nlog_total_mib = 512"),
            1024 * 1024 * 1024
        );
    }

    // covers UP-40
    #[test]
    fn log_buffer_mib_is_typed_bounded_and_written() {
        assert_eq!(Settings::default().log_buffer_bytes(), 64 * 1024 * 1024);
        let mib = |text: &str| toml::from_str::<Settings>(text).unwrap().log_buffer_bytes();
        assert_eq!(mib("log_buffer_mib = 128"), 128 * 1024 * 1024);
        assert_eq!(mib("log_buffer_mib = 0"), 8 * 1024 * 1024);
        assert_eq!(mib("log_buffer_mib = 999999"), 1024 * 1024 * 1024);
        assert!(toml::from_str::<Settings>("log_buffer_mib = 1.5").is_err());

        let dir = tempfile::tempdir().unwrap();
        let written = set_log_buffer_mib(dir.path(), 32).unwrap();
        assert_eq!(written.log_buffer_mib, 32);
        assert_eq!(load_settings(dir.path()).unwrap(), written);
    }

    // covers UP-127: the Settings view's log limits are refused out of range, never clamped into
    // the file, and each edge of the range is written.
    #[test]
    fn log_setters_refuse_values_out_of_range() {
        let dir = tempfile::tempdir().unwrap();
        type Setter = fn(&Path, u32) -> Result<Settings, SettingsError>;
        let setters: [(Setter, _); 3] = [
            (set_log_buffer_lines, LOG_BUFFER_LINES_RANGE),
            (set_log_buffer_mib, LOG_BUFFER_MIB_RANGE),
            (set_log_total_mib, LOG_TOTAL_MIB_RANGE),
        ];
        for (set, range) in setters.clone() {
            for bad in [range.start() - 1, range.end() + 1] {
                let refused = set(dir.path(), bad);
                assert!(
                    matches!(refused, Err(SettingsError::Invalid { .. })),
                    "{bad}: {refused:?}"
                );
                assert!(!dir.path().join(SETTINGS_FILE).exists(), "nothing written");
            }
        }
        for (set, range) in setters.clone() {
            set(dir.path(), *range.start()).unwrap();
            set(dir.path(), *range.end()).unwrap();
        }
        let written = load_settings(dir.path()).unwrap();
        assert_eq!(written.log_buffer_lines, 1_000_000);
        assert_eq!(written.log_buffer_mib, 1024);
        assert_eq!(written.log_total_mib, 16_384);
    }

    // covers UP-127
    #[test]
    fn kubeconfig_paths_are_written_checked_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(SETTINGS_FILE), "watch_mode = \"on_view\"\n").unwrap();
        let paths = vec![
            PathBuf::from("~/extra/config"),
            PathBuf::from("/abs/config"),
        ];
        let written = set_kubeconfig_paths(dir.path(), &paths).unwrap();
        assert_eq!(written.kubeconfig_paths, paths);
        assert_eq!(written.watch_mode, WatchMode::OnView);
        assert_eq!(load_settings(dir.path()).unwrap(), written);

        for bad in [
            vec![PathBuf::from("relative/config")],
            vec![PathBuf::from("/a"), PathBuf::from("/a")],
        ] {
            assert!(matches!(
                set_kubeconfig_paths(dir.path(), &bad),
                Err(SettingsError::Invalid { .. })
            ));
        }
        assert_eq!(load_settings(dir.path()).unwrap().kubeconfig_paths, paths);

        set_kubeconfig_paths(dir.path(), &[]).unwrap();
        let text = std::fs::read_to_string(dir.path().join(SETTINGS_FILE)).unwrap();
        assert!(!text.contains("kubeconfig_paths"), "{text}");
    }

    // covers UP-127: PATH entries must be absolute folders. `None` removes
    // the override, so the default applies.
    #[test]
    fn path_is_checked_and_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let written = set_path_override(dir.path(), Some("/opt/bin:/usr/bin")).unwrap();
        assert_eq!(written.path.as_deref(), Some("/opt/bin:/usr/bin"));
        for bad in ["bin:/usr/bin", "/usr/bin::/bin", "~/bin", "/usr/bin\0x"] {
            assert!(
                matches!(
                    set_path_override(dir.path(), Some(bad)),
                    Err(SettingsError::Invalid { .. })
                ),
                "{bad}"
            );
        }

        let written = set_path_override(dir.path(), None).unwrap();
        assert_eq!(written.path, None);
        let text = std::fs::read_to_string(dir.path().join(SETTINGS_FILE)).unwrap();
        assert!(!text.contains("path"), "{text}");
    }

    // covers UP-127: protecting local clusters is a revocation and goes through without file
    // locks; unprotecting them loosens the write gate and is refused without a real lock.
    #[test]
    fn protect_local_clusters_needs_a_lock_only_to_turn_off() {
        let no_lock: TryLock = |_| Err(io::Error::from_raw_os_error(libc::ENOLCK));
        let dir = tempfile::tempdir().unwrap();
        let on = set_protect_local_clusters_with(dir.path(), true, None, no_lock).unwrap();
        assert!(on.protect_local_clusters);
        let confirmed = Some(SettingsRevision::of(&on));
        let refused =
            set_protect_local_clusters_with(dir.path(), false, confirmed.clone(), no_lock);
        assert!(matches!(refused, Err(SettingsError::Write { .. })));
        assert!(load_settings(dir.path()).unwrap().protect_local_clusters);

        let off = set_protect_local_clusters(dir.path(), false, confirmed).unwrap();
        assert!(!off.protect_local_clusters);
        assert_eq!(load_settings(dir.path()).unwrap(), off);
    }

    // covers UP-127: turning protection off was confirmed over one settings file; if the file
    // changed since, or no confirmation came with it, nothing is written and protection stays.
    #[test]
    fn unprotect_is_refused_over_settings_changed_since_confirmed() {
        let dir = tempfile::tempdir().unwrap();
        set_protect_local_clusters(dir.path(), true, None).unwrap();
        let shown = set_log_buffer_lines(dir.path(), 5000).unwrap();
        let confirmed = SettingsRevision::of(&shown);
        // Another save lands between the confirmation and the write.
        let newer = set_log_buffer_lines(dir.path(), 6000).unwrap();
        assert_ne!(SettingsRevision::of(&newer), confirmed);
        let text = std::fs::read_to_string(dir.path().join(SETTINGS_FILE)).unwrap();

        for stale in [Some(confirmed.clone()), None] {
            let refused = set_protect_local_clusters(dir.path(), false, stale);
            assert!(
                matches!(refused, Err(SettingsError::ProtectionConfirmationStale)),
                "{refused:?}"
            );
            let after = std::fs::read_to_string(dir.path().join(SETTINGS_FILE)).unwrap();
            assert_eq!(after, text, "nothing written");
            assert!(load_settings(dir.path()).unwrap().protect_local_clusters);
        }
        let refused = SettingsWrite::ProtectLocalClusters {
            on: false,
            confirmed: Some(confirmed),
        }
        .write(dir.path());
        assert!(refused.is_err());

        // Confirmed over the file as it is now, it goes through.
        let off = SettingsWrite::ProtectLocalClusters {
            on: false,
            confirmed: Some(SettingsRevision::of(&load_settings(dir.path()).unwrap())),
        }
        .write(dir.path())
        .unwrap();
        assert!(!off.protect_local_clusters);
        assert_eq!(off.log_buffer_lines, 6000);
    }

    // covers UP-127: the confirmation is over the whole file, so an edit to a key this version
    // ignores, which leaves the settings as read unchanged, still asks again.
    #[test]
    fn unprotect_is_refused_after_an_edit_to_an_ignored_key() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(SETTINGS_FILE);
        set_protect_local_clusters(dir.path(), true, None).unwrap();
        let shown = load_settings(dir.path()).unwrap();
        let confirmed = SettingsRevision::of(&shown);
        let mut text = std::fs::read_to_string(&file).unwrap();
        text.push_str("\nsome_future_key = true\n");
        std::fs::write(&file, &text).unwrap();
        assert_eq!(
            load_settings(dir.path()).unwrap(),
            shown,
            "the same settings"
        );

        let refused = set_protect_local_clusters(dir.path(), false, Some(confirmed));
        assert!(
            matches!(refused, Err(SettingsError::ProtectionConfirmationStale)),
            "{refused:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            text,
            "nothing written"
        );

        // Asked again over the file as it is now, it goes through.
        let now = SettingsRevision::of(&load_settings(dir.path()).unwrap());
        let off = set_protect_local_clusters(dir.path(), false, Some(now)).unwrap();
        assert!(!off.protect_local_clusters);
    }

    // covers UP-127: confirmed over the file as it still is, turning protection off goes through,
    // first run included; settings read from no file match none.
    #[test]
    fn unprotect_goes_through_over_an_unchanged_file_and_only_a_read_one() {
        let dir = tempfile::tempdir().unwrap();
        let first_run = SettingsRevision::of(&load_settings(dir.path()).unwrap());
        let off = set_protect_local_clusters(dir.path(), false, Some(first_run)).unwrap();
        assert!(!off.protect_local_clusters);

        let on = set_protect_local_clusters(dir.path(), true, None).unwrap();
        // What a save returns stamps the file it wrote.
        let off = set_protect_local_clusters(dir.path(), false, Some(SettingsRevision::of(&on)));
        assert!(!off.unwrap().protect_local_clusters);

        set_protect_local_clusters(dir.path(), true, None).unwrap();
        let built = Settings {
            protect_local_clusters: true,
            ..Settings::default()
        };
        assert_eq!(
            load_settings(dir.path()).unwrap(),
            built,
            "the same settings"
        );
        let refused =
            set_protect_local_clusters(dir.path(), false, Some(SettingsRevision::of(&built)));
        assert!(
            matches!(refused, Err(SettingsError::ProtectionConfirmationStale)),
            "{refused:?}"
        );
        let fallback = load_settings(dir.path()).unwrap().unreadable_fallback();
        let refused =
            set_protect_local_clusters(dir.path(), false, Some(SettingsRevision::of(&fallback)));
        assert!(refused.is_err());
        assert!(load_settings(dir.path()).unwrap().protect_local_clusters);
    }

    // covers UP-127: a file that cannot be read or parsed under the save lock never turns
    // protection off, whatever was confirmed.
    #[test]
    fn unprotect_is_refused_over_an_unreadable_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(SETTINGS_FILE);
        set_protect_local_clusters(dir.path(), true, None).unwrap();
        let confirmed = SettingsRevision::of(&load_settings(dir.path()).unwrap());
        let text = std::fs::read(&file).unwrap();

        let mut bad = text.clone();
        bad.extend_from_slice(b"\nnot toml\n");
        let mut not_utf8 = text.clone();
        not_utf8.extend_from_slice(b"\n# \xff\n");
        for broken in [bad, not_utf8] {
            std::fs::write(&file, &broken).unwrap();
            let refused = set_protect_local_clusters(dir.path(), false, Some(confirmed.clone()));
            assert!(refused.is_err(), "{refused:?}");
            assert_eq!(std::fs::read(&file).unwrap(), broken, "nothing written");
        }

        // Gone behind a link that leads nowhere: not a first run, and refused too.
        std::fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(dir.path().join("elsewhere.toml"), &file).unwrap();
        let refused = set_protect_local_clusters(dir.path(), false, Some(confirmed));
        assert!(refused.is_err(), "{refused:?}");
        assert!(std::fs::read(dir.path().join("elsewhere.toml")).is_err());
    }

    // covers UP-127: in one save with other settings, turning protection off is checked against
    // the file as read under the lock, before any of them is applied; refused, none is written.
    #[test]
    fn a_batch_that_unprotects_is_all_or_nothing_on_its_confirmation() {
        let dir = tempfile::tempdir().unwrap();
        let shown = set_protect_local_clusters(dir.path(), true, None).unwrap();
        let confirmed = SettingsRevision::of(&shown);
        let batch = |confirmed| {
            vec![
                SettingsWrite::ProtectLocalClusters {
                    on: false,
                    confirmed,
                },
                SettingsWrite::LogBufferLines(5000),
            ]
        };
        set_desktop_notifications(dir.path(), true).unwrap();
        let text = std::fs::read_to_string(dir.path().join(SETTINGS_FILE)).unwrap();
        for stale in [Some(confirmed), None] {
            let refused = SettingsWrite::write_all(dir.path(), &batch(stale));
            assert!(
                matches!(refused, Err(SettingsError::ProtectionConfirmationStale)),
                "{refused:?}"
            );
            let after = std::fs::read_to_string(dir.path().join(SETTINGS_FILE)).unwrap();
            assert_eq!(after, text, "nothing written");
        }
        let now = SettingsRevision::of(&load_settings(dir.path()).unwrap());
        let written = SettingsWrite::write_all(dir.path(), &batch(Some(now))).unwrap();
        assert!(!written.protect_local_clusters);
        assert_eq!(written.log_buffer_lines, 5000);
    }

    // covers UP-127: entries the file already lists stay accepted as they are, even ones the
    // view would not add (relative, or listed twice by hand); new ones are still checked.
    #[test]
    fn kubeconfig_paths_keep_entries_already_saved() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(SETTINGS_FILE),
            "kubeconfig_paths = [\"rel/config\", \"/dup\", \"/dup\"]\n",
        )
        .unwrap();
        let mut paths: Vec<PathBuf> = ["rel/config", "/dup", "/dup", "/new"]
            .iter()
            .map(PathBuf::from)
            .collect();
        let written = set_kubeconfig_paths(dir.path(), &paths).unwrap();
        assert_eq!(written.kubeconfig_paths, paths);

        paths.push(PathBuf::from("other/rel"));
        assert!(set_kubeconfig_paths(dir.path(), &paths).is_err());
        paths.pop();
        paths.push(PathBuf::from("/new"));
        assert!(set_kubeconfig_paths(dir.path(), &paths).is_err());
        paths.pop();
        paths.push(PathBuf::from("/dup"));
        assert!(set_kubeconfig_paths(dir.path(), &paths).is_err());
    }

    // covers UP-12
    #[test]
    fn parses_all_fields_and_ignores_unknown_keys() {
        let settings: Settings = toml::from_str(
            r#"
            ai_exposed_clusters = [{ context = "kind-dev", server = "https://127.0.0.1:6443" }]
            kubeconfig_paths = ["~/extra/config", "/abs/config"]
            path = "/custom/bin:/usr/bin"
            watch_mode = "on_view"
            appearance = "dark"
            some_future_key = 3

            [cluster_watch_mode]
            big-prod = "on_view"
            small = "all"
            "#,
        )
        .unwrap();
        assert_eq!(settings.path.as_deref(), Some("/custom/bin:/usr/bin"));
        assert_eq!(settings.watch_mode, WatchMode::OnView);
        assert_eq!(settings.appearance, Appearance::Dark);
        assert_eq!(settings.watch_mode_for("small"), WatchMode::All);
        assert_eq!(settings.watch_mode_for("other"), WatchMode::OnView);
        assert_eq!(
            settings.expanded_kubeconfig_paths(Some(Path::new("/home/me"))),
            vec![
                PathBuf::from("/home/me/extra/config"),
                PathBuf::from("/abs/config")
            ]
        );
    }

    // The `helm` binary setting was retired (Helm releases are read natively): a file that still
    // has it loads, the key is ignored and every other setting in the file applies.
    #[test]
    fn a_retired_helm_key_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(SETTINGS_FILE),
            "helm = \"/opt/helm\"\npath = \"/custom/bin\"\nwatch_mode = \"on_view\"\n",
        )
        .unwrap();
        let settings = load_settings(dir.path()).unwrap();
        assert_eq!(settings.path.as_deref(), Some("/custom/bin"));
        assert_eq!(settings.watch_mode, WatchMode::OnView);
        // A later write keeps the keys it does not own, the stale one included.
        set_path_override(dir.path(), None).unwrap();
        assert_eq!(
            load_settings(dir.path()).unwrap().watch_mode,
            WatchMode::OnView
        );
    }

    // The retired AI exposure keys load as unknown keys in any shape a past version accepted or
    // refused, are not taken for a misspelling, and survive an edit.
    #[test]
    fn retired_ai_exposure_keys_are_ignored() {
        for old in [
            "ai_exposed_clusters = [{ context = \"dev\", server = \"https://dev\" }]\n",
            "ai_exposed_clusters = [\"dev\"]\n",
            "[[ai_exposed_clusters]]\ncontext = \"dev\"\nserver = \"https://d\"\nnamespace = [\"\"]\n\
             [[ai_exposed_clusters]]\ncontext = \"dev\"\nserver = \"https://d/\"\nkinds = [\" \"]\n",
        ] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join(SETTINGS_FILE), old).unwrap();
            let loaded = load_settings(dir.path()).unwrap();
            assert_eq!(
                Settings {
                    file_stamp: FileStamp::default(),
                    ..loaded
                },
                Settings::default(),
                "{old}"
            );
            let table: toml::Table = toml::from_str(old).unwrap();
            assert!(misspelled_keys(&table).is_empty(), "{old}");
            set_trusted(dir.path(), "dev", Some("https://dev")).unwrap();
            let raw = std::fs::read_to_string(dir.path().join(SETTINGS_FILE)).unwrap();
            assert!(raw.contains("ai_exposed_clusters"), "{raw}");
        }
    }

    #[test]
    fn rejects_unknown_watch_mode() {
        assert!(toml::from_str::<Settings>("watch_mode = \"sometimes\"").is_err());
    }

    #[test]
    fn rejects_unknown_appearance() {
        assert!(toml::from_str::<Settings>("appearance = \"sepia\"").is_err());
        assert!(toml::from_str::<Settings>("appearance = \"Dark\"").is_err());
    }

    // covers UP-155
    #[test]
    fn the_keymap_is_off_until_chosen_and_is_one_typed_key() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load_settings(dir.path()).unwrap().keymap, Keymap::Default);
        assert!(toml::from_str::<Settings>("keymap = \"vim\"").is_err());

        let saved = SettingsWrite::Keymap(Keymap::Terminal)
            .write(dir.path())
            .unwrap();
        assert_eq!(saved.keymap, Keymap::Terminal);
        let text = std::fs::read_to_string(dir.path().join(SETTINGS_FILE)).unwrap();
        assert_eq!(text.trim(), "keymap = \"terminal\"");
        assert_eq!(
            SettingsWrite::Keymap(Keymap::Terminal).field().key(),
            "keymap"
        );

        let mut settings = Settings::default();
        assert!(!SettingsWrite::Keymap(Keymap::Terminal).holds_in(&settings));
        SettingsWrite::Keymap(Keymap::Terminal).apply(&mut settings);
        assert!(SettingsWrite::Keymap(Keymap::Terminal).holds_in(&settings));
    }

    #[test]
    fn the_text_size_is_clamped_and_remembered_as_one_typed_key() {
        let dir = tempfile::tempdir().unwrap();
        let fresh = load_settings(dir.path()).unwrap();
        assert_eq!(fresh.text_size_px(), DEFAULT_TEXT_SIZE);
        assert_eq!(DEFAULT_TEXT_SIZE, 15);

        let saved = set_text_size(dir.path(), 18).unwrap();
        assert_eq!(saved.text_size_px(), 18);
        let text = std::fs::read_to_string(dir.path().join(SETTINGS_FILE)).unwrap();
        assert_eq!(text.trim(), "text_size = 18");
        assert_eq!(load_settings(dir.path()).unwrap().text_size_px(), 18);

        // Out of range, the write keeps it within the range.
        assert_eq!(set_text_size(dir.path(), 99).unwrap().text_size, 22);
        assert_eq!(set_text_size(dir.path(), 3).unwrap().text_size, 11);
        // A hand-edited file out of range reads as the nearest size in range.
        std::fs::write(dir.path().join(SETTINGS_FILE), "text_size = 40\n").unwrap();
        assert_eq!(load_settings(dir.path()).unwrap().text_size_px(), 22);
        assert!(toml::from_str::<Settings>("text_size = \"big\"").is_err());

        // The default size leaves no key behind.
        let reset = set_text_size(dir.path(), DEFAULT_TEXT_SIZE).unwrap();
        assert_eq!(reset.text_size, DEFAULT_TEXT_SIZE);
        let text = std::fs::read_to_string(dir.path().join(SETTINGS_FILE)).unwrap();
        assert!(!text.contains("text_size"), "{text}");
    }

    // covers UP-126
    #[test]
    fn a_settings_write_changes_its_own_key_only() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(SETTINGS_FILE), "future_key = 1\n").unwrap();
        let s = SettingsWrite::WatchMode(WatchMode::OnView)
            .write(dir.path())
            .unwrap();
        assert_eq!(s.watch_mode, WatchMode::OnView);
        let s = SettingsWrite::DesktopNotifications(true)
            .write(dir.path())
            .unwrap();
        assert_eq!(s.desktop_notifications, Some(true));
        assert_eq!(s.watch_mode, WatchMode::OnView);
        let text = std::fs::read_to_string(dir.path().join(SETTINGS_FILE)).unwrap();
        assert!(!text.contains("appearance"), "{text}");
        assert!(text.contains("future_key"), "{text}");
        assert!(!text.contains("cluster_watch_mode"), "{text}");
    }

    /// Every write, applied in memory, gives the settings it writes to the file, which then
    /// hold it.
    fn assert_apply_matches_write(file: &str, writes: &[SettingsWrite]) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(SETTINGS_FILE), file).unwrap();
        let mut in_memory = load_settings(dir.path()).unwrap();
        for write in writes {
            write.apply(&mut in_memory);
            let written = write.write(dir.path()).unwrap();
            assert_eq!(in_memory, written, "{write:?}");
            assert!(write.holds_in(&written), "{write:?}");
        }
    }

    #[test]
    fn two_spellings_of_a_server_are_one_field() {
        let cpu = ThresholdMetric::CpuPercent;
        let write = |server: &str| SettingsWrite::Threshold {
            cluster: Some(ClusterPin::new("prod", server)),
            metric: cpu,
            value: Some(70),
        };
        assert_eq!(
            write("https://prod.example:6443/").field(),
            write("https://prod.example:6443").field()
        );
        let alerts = |server: &str| SettingsWrite::ClusterAlerts {
            cluster: ClusterPin::new("prod", server),
            enabled: Some(true),
        };
        assert_eq!(alerts("https://p/").field(), alerts("https://p").field());
    }

    #[test]
    fn writes_are_saved_all_or_none() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(SETTINGS_FILE);
        std::fs::write(&file, "thresholds = 1\n").unwrap();
        let threshold = SettingsWrite::Threshold {
            cluster: None,
            metric: ThresholdMetric::CpuPercent,
            value: Some(80),
        };
        let writes = [SettingsWrite::Appearance(Appearance::Dark), threshold];
        assert!(SettingsWrite::write_all(dir.path(), &writes).is_err());
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "thresholds = 1\n",
            "a refused write leaves the others unwritten"
        );

        let ok = tempfile::tempdir().unwrap();
        let written = SettingsWrite::write_all(ok.path(), &writes).unwrap();
        assert_eq!(written.appearance, Appearance::Dark);
        assert_eq!(written, load_settings(ok.path()).unwrap());

        let empty = tempfile::tempdir().unwrap();
        let clear = SettingsWrite::Threshold {
            cluster: None,
            metric: ThresholdMetric::CpuPercent,
            value: None,
        };
        SettingsWrite::write_all(empty.path(), &[clear]).unwrap();
        assert!(
            !empty.path().join(SETTINGS_FILE).exists(),
            "clearing what is not set writes nothing"
        );
    }

    // #1099: forgetting a cluster's saved background sign-in removes it at once, whatever it
    // is, keeps the entry and other clusters' consents, and writes nothing when none is saved.
    #[test]
    fn forgetting_a_saved_sign_in_removes_it_and_nothing_else() {
        use crate::keep_watching::{SavedSignIn, WatchedCluster};
        let dir = tempfile::tempdir().unwrap();
        let sign_in = SavedSignIn {
            salt: "01".repeat(16),
            seal: "02".repeat(32),
            program: "/usr/local/bin/aws".to_owned(),
            sha256: "03".repeat(32),
        };
        let route = "https://a.example";
        for context in ["dev", "prod"] {
            set_watched_cluster(
                dir.path(),
                context,
                Some(WatchedCluster::new(context, route)),
            )
            .unwrap();
            set_watched_sign_in(
                dir.path(),
                context,
                route,
                WatchedSignIn::Save(sign_in.clone()),
            )
            .unwrap();
        }
        forget_watched_sign_in(dir.path(), "dev").unwrap();
        let reloaded = load_settings(dir.path()).unwrap();
        let saved = |context: &str| {
            reloaded
                .watched_cluster(context)
                .map(|entry| entry.sign_in.clone())
        };
        assert_eq!(
            saved("dev"),
            Some(None),
            "the entry stays, its consent goes"
        );
        assert_eq!(saved("prod"), Some(Some(sign_in)));
        let path = dir.path().join(SETTINGS_FILE);
        let before = std::fs::read_to_string(&path).unwrap();
        forget_watched_sign_in(dir.path(), "dev").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    }

    // #1016: a background sign-in consent is saved only with its own entry and route, kept when
    // keep watching is turned on again on that route, and removed with the entry or on its own.
    #[test]
    fn a_saved_sign_in_belongs_to_its_entry_and_route() {
        use crate::keep_watching::{KeepWatchingOn, SavedSignIn, WatchedCluster};
        let dir = tempfile::tempdir().unwrap();
        let sign_in = SavedSignIn {
            salt: "01".repeat(16),
            seal: "02".repeat(32),
            program: "/usr/local/bin/aws".to_owned(),
            sha256: "03".repeat(32),
        };
        let saved = |settings: &Settings| {
            settings
                .watched_cluster("dev")
                .and_then(|entry| entry.sign_in.clone())
        };
        let route = "https://a.example";
        // No entry: nothing is saved, and no entry is made.
        let none = set_watched_sign_in(
            dir.path(),
            "dev",
            route,
            WatchedSignIn::Save(sign_in.clone()),
        )
        .unwrap();
        assert!(none.watched_clusters.is_empty());
        set_watched_cluster(dir.path(), "dev", Some(WatchedCluster::new("dev", route))).unwrap();
        // Another route: nothing.
        let other = set_watched_sign_in(
            dir.path(),
            "dev",
            "https://b.example",
            WatchedSignIn::Save(sign_in.clone()),
        )
        .unwrap();
        assert_eq!(saved(&other), None);
        let written = set_watched_sign_in(
            dir.path(),
            "dev",
            route,
            WatchedSignIn::Save(sign_in.clone()),
        )
        .unwrap();
        assert_eq!(saved(&written), Some(sign_in.clone()));
        let reloaded = load_settings(dir.path()).unwrap();
        assert_eq!(saved(&reloaded), Some(sign_in.clone()));
        let text = std::fs::read_to_string(dir.path().join(SETTINGS_FILE)).unwrap();
        assert!(text.contains("sha256 = "), "typed fields: {text}");

        // Turned on again on the same route, from the toggle or a Settings save, it stays.
        let again = set_watched_cluster(dir.path(), "dev", Some(WatchedCluster::new("dev", route)))
            .unwrap();
        assert_eq!(saved(&again), Some(sign_in.clone()));
        let on = |server: &str| SettingsWrite::KeepWatching {
            context: "dev".to_owned(),
            on: Some(KeepWatchingOn {
                server: server.to_owned(),
                definition: 1,
                sign_in: None,
            }),
        };
        let saved_again = SettingsWrite::write_all(dir.path(), &[on(route)]).unwrap();
        assert_eq!(saved(&saved_again), Some(sign_in.clone()));
        let mut applied = saved_again.clone();
        on(route).apply(&mut applied);
        assert_eq!(saved(&applied), Some(sign_in.clone()));
        // On another route it is gone.
        let moved = SettingsWrite::write_all(dir.path(), &[on("https://b.example")]).unwrap();
        assert_eq!(saved(&moved), None);
        set_watched_cluster(dir.path(), "dev", Some(WatchedCluster::new("dev", route))).unwrap();
        set_watched_sign_in(
            dir.path(),
            "dev",
            route,
            WatchedSignIn::Save(sign_in.clone()),
        )
        .unwrap();

        // Another consent is not removed in its place.
        let mut other = sign_in.clone();
        other.seal = "04".repeat(32);
        let kept =
            set_watched_sign_in(dir.path(), "dev", route, WatchedSignIn::Remove(other)).unwrap();
        assert_eq!(saved(&kept), Some(sign_in.clone()));
        // Removed on its own, and the entry stays.
        let cleared = set_watched_sign_in(
            dir.path(),
            "dev",
            route,
            WatchedSignIn::Remove(sign_in.clone()),
        )
        .unwrap();
        assert_eq!(saved(&cleared), None);
        assert!(cleared.watched_cluster("dev").is_some());
        // And with the entry.
        set_watched_sign_in(
            dir.path(),
            "dev",
            route,
            WatchedSignIn::Save(sign_in.clone()),
        )
        .unwrap();
        let off = set_watched_cluster(dir.path(), "dev", None).unwrap();
        assert!(off.watched_clusters.is_empty());
        let again = set_watched_cluster(dir.path(), "dev", Some(WatchedCluster::new("dev", route)))
            .unwrap();
        assert_eq!(
            saved(&again),
            None,
            "turning it on again brings nothing back"
        );
    }

    // covers UP-138: Settings saves keep watching per context and server, reloads it, and a
    // save past the cap is refused whole.
    #[test]
    fn keep_watching_is_saved_reloaded_and_capped() {
        use crate::keep_watching::{KeepWatchingOn, MAX_WATCHED_CLUSTERS};
        let on = |context: &str| SettingsWrite::KeepWatching {
            context: context.to_owned(),
            on: Some(KeepWatchingOn {
                server: format!("https://{context}.example"),
                definition: 1,
                sign_in: None,
            }),
        };
        let off = |context: &str| SettingsWrite::KeepWatching {
            context: context.to_owned(),
            on: None,
        };
        assert_apply_matches_write(
            "future_key = 1\n",
            &[on("beta"), on("alpha"), off("beta"), off("gamma")],
        );
        let dir = tempfile::tempdir().unwrap();
        let written =
            SettingsWrite::write_all(dir.path(), &[on("beta"), on("alpha"), off("gamma")]).unwrap();
        let reloaded = load_settings(dir.path()).unwrap();
        assert_eq!(written, reloaded);
        let contexts: Vec<_> = reloaded
            .watched_clusters
            .iter()
            .map(|e| (e.context.as_str(), e.server.as_str()))
            .collect();
        assert_eq!(
            contexts,
            [
                ("alpha", "https://alpha.example"),
                ("beta", "https://beta.example")
            ]
        );
        assert!(on("alpha").holds_in(&reloaded));
        assert!(off("gamma").holds_in(&reloaded));
        assert!(!off("beta").holds_in(&reloaded));
        // The same context at another server is another entry.
        let moved = SettingsWrite::KeepWatching {
            context: "alpha".into(),
            on: Some(KeepWatchingOn {
                server: "https://elsewhere.example".into(),
                definition: 2,
                sign_in: None,
            }),
        };
        assert!(!moved.holds_in(&reloaded));

        let after = SettingsWrite::write_all(dir.path(), &[off("alpha"), off("beta")]).unwrap();
        assert!(after.watched_clusters.is_empty());
        assert!(
            !std::fs::read_to_string(dir.path().join(SETTINGS_FILE))
                .unwrap()
                .contains("watched_clusters")
        );

        // Full: one more is refused with the toggle's words, and nothing of the save is written.
        let full: Vec<_> = (0..MAX_WATCHED_CLUSTERS)
            .map(|i| on(&format!("c{i:02}")))
            .collect();
        SettingsWrite::write_all(dir.path(), &full).unwrap();
        let before = std::fs::read_to_string(dir.path().join(SETTINGS_FILE)).unwrap();
        let refused = SettingsWrite::write_all(
            dir.path(),
            &[on("extra"), SettingsWrite::Appearance(Appearance::Dark)],
        )
        .unwrap_err();
        assert!(
            refused
                .to_string()
                .contains(&crate::keep_watching::too_many_watched()),
            "{refused}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join(SETTINGS_FILE)).unwrap(),
            before
        );
        // One turned off in the same save makes room.
        let swapped = SettingsWrite::write_all(dir.path(), &[off("c00"), on("extra")]).unwrap();
        assert_eq!(swapped.watched_clusters.len(), MAX_WATCHED_CLUSTERS);
        assert!(swapped.watched_cluster("extra").is_some());
        assert!(swapped.watched_cluster("c00").is_none());
    }

    #[test]
    fn a_settings_write_applies_in_memory_as_it_writes() {
        assert_apply_matches_write(
            "future_key = 1\n",
            &[
                SettingsWrite::Appearance(Appearance::Dark),
                SettingsWrite::DesktopNotifications(true),
                SettingsWrite::WatchMode(WatchMode::OnView),
                SettingsWrite::WatchMode(WatchMode::All),
            ],
        );
        assert!(!SettingsWrite::Appearance(Appearance::Dark).holds_in(&Settings::default()));
        let prod = ClusterPin::new("prod", "https://prod.example:6443");
        let dev = ClusterPin::new("dev", "https://dev.example:6443");
        let cpu = ThresholdMetric::CpuPercent;
        let pending = ThresholdMetric::PendingPodSeconds;
        let threshold = |cluster: Option<&ClusterPin>, metric, value| SettingsWrite::Threshold {
            cluster: cluster.cloned(),
            metric,
            value,
        };
        assert_apply_matches_write(
            "[thresholds]\nmemory_percent = 70\n\n[[thresholds.clusters]]\ncontext = \"dev\"\n\
             server = \"https://dev.example:6443/\"\ncpu_percent = 50\n",
            &[
                threshold(None, cpu, Some(80)),
                threshold(Some(&prod), cpu, Some(70)),
                threshold(Some(&prod), pending, Some(600)),
                threshold(Some(&prod), cpu, None),
                threshold(Some(&dev), cpu, Some(60)),
                threshold(Some(&dev), cpu, None),
                threshold(Some(&prod), pending, None),
                threshold(None, ThresholdMetric::MemoryPercent, None),
                SettingsWrite::ClusterAlerts {
                    cluster: prod.clone(),
                    enabled: Some(false),
                },
                SettingsWrite::ClusterAlerts {
                    cluster: prod.clone(),
                    enabled: Some(true),
                },
                SettingsWrite::ClusterAlerts {
                    cluster: prod.clone(),
                    enabled: None,
                },
                SettingsWrite::ClusterWatchMode {
                    context: "prod".into(),
                    mode: Some(WatchMode::OnView),
                },
                SettingsWrite::ClusterWatchMode {
                    context: "prod".into(),
                    mode: None,
                },
            ],
        );
        assert_eq!(
            threshold(Some(&prod), cpu, Some(1)).field().key(),
            "thresholds.clusters.prod.cpu_percent"
        );
        assert_eq!(
            SettingsWrite::WatchMode(WatchMode::OnView).field().key(),
            "watch_mode"
        );
    }

    // covers UP-32
    #[test]
    fn appearance_is_written_and_keeps_other_keys() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(SETTINGS_FILE),
            "watch_mode = \"on_view\"\nfuture_key = 1\n",
        )
        .unwrap();
        let s = set_appearance(dir.path(), Appearance::Light).unwrap();
        assert_eq!(s.appearance, Appearance::Light);
        let s = set_appearance(dir.path(), Appearance::System).unwrap();
        assert_eq!(s.appearance, Appearance::System);
        let loaded = load_settings(dir.path()).unwrap();
        assert_eq!(loaded, s);
        assert_eq!(loaded.watch_mode, WatchMode::OnView);
        let text = std::fs::read_to_string(dir.path().join(SETTINGS_FILE)).unwrap();
        assert!(text.contains("appearance = \"system\""), "{text}");
        assert!(text.contains("future_key"), "unknown keys survive: {text}");
    }

    #[test]
    fn config_dir_prefers_override() {
        for layout in [ConfigLayout::MacOs, ConfigLayout::Xdg] {
            assert_eq!(
                config_dir_from(
                    layout,
                    Some("/tmp/x".into()),
                    Some("/xdg".into()),
                    Some("/home/me".into())
                )
                .unwrap(),
                PathBuf::from("/tmp/x")
            );
            assert!(config_dir_from(layout, Some("".into()), None, None).is_err());
        }
    }

    #[test]
    fn config_dir_on_macos_is_application_support() {
        assert_eq!(
            config_dir_from(
                ConfigLayout::MacOs,
                None,
                Some("/xdg".into()),
                Some("/Users/me".into())
            )
            .unwrap(),
            PathBuf::from("/Users/me/Library/Application Support/Flint")
        );
    }

    #[test]
    fn config_dir_on_linux_follows_xdg() {
        let dir = |xdg: Option<&str>| {
            config_dir_from(
                ConfigLayout::Xdg,
                Some("".into()),
                xdg.map(PathBuf::from),
                Some("/home/me".into()),
            )
            .unwrap()
        };
        assert_eq!(dir(Some("/xdg")), PathBuf::from("/xdg/flint"));
        assert_eq!(dir(None), PathBuf::from("/home/me/.config/flint"));
        // An empty or relative XDG_CONFIG_HOME is ignored, as the spec says.
        assert_eq!(dir(Some("")), PathBuf::from("/home/me/.config/flint"));
        assert_eq!(dir(Some("rel")), PathBuf::from("/home/me/.config/flint"));
        assert!(config_dir_from(ConfigLayout::Xdg, None, None, None).is_err());
    }

    #[test]
    fn host_layout_matches_the_target() {
        let want = if cfg!(target_os = "macos") {
            ConfigLayout::MacOs
        } else {
            ConfigLayout::Xdg
        };
        assert_eq!(ConfigLayout::HOST, want);
    }

    // covers UP-55: trust is pinned to the context and its server.
    #[test]
    fn trust_needs_name_and_server() {
        let settings: Settings = toml::from_str(
            r#"
            protect_local_clusters = true
            [[trusted_clusters]]
            context = "staging"
            server = "https://staging.example:6443"
            "#,
        )
        .unwrap();
        assert!(settings.protect_local_clusters);
        assert!(!Settings::default().protect_local_clusters);
        assert!(Settings::default().trusted_clusters.is_empty());
        assert!(
            settings
                .trust("staging", Some("https://staging.example:6443/"))
                .is_trusted()
        );
        assert_eq!(
            settings.trust("staging", Some("https://prod.example:6443")),
            TrustState::ServerChanged {
                trusted_server: "https://staging.example:6443".into()
            }
        );
        assert!(!settings.trust("staging", None).is_trusted());
        assert_eq!(
            settings.trust("prod", Some("https://staging.example:6443")),
            TrustState::NotTrusted
        );
        assert!(toml::from_str::<Settings>("trusted_clusters = [\"staging\"]").is_err());
    }

    // covers UP-54: a settings.toml that does not parse opens nothing up. It may have said
    // `protect_local_clusters = true`, so a known local context is protected until the file
    // parses again; a missing or valid file keeps its exemption. Another context on a loopback
    // address is protected either way.
    #[test]
    fn an_unreadable_file_protects_local_clusters_and_trusts_nothing() {
        use crate::protection::{Protection, SessionUnlocks, protection};
        let unlocks = SessionUnlocks::default();
        let loopback = Some("https://127.0.0.1:8443");
        let of = |s: &Settings| protection(s, &unlocks, "kind-dev", loopback, None);
        let other = |s: &Settings| protection(s, &unlocks, "team-dev", loopback, None);

        let dir = tempfile::tempdir().unwrap();
        let (missing, error) = load_settings_or_fallback(dir.path());
        assert_eq!(error, None);
        assert_eq!(of(&missing), Protection::Local);
        assert_eq!(other(&missing), Protection::Protected);

        std::fs::write(
            dir.path().join(SETTINGS_FILE),
            "protect_local_clusters = true\n\
             trusted_clusters = [{ context = \"team-dev\", server = \"https://127.0.0.1:8443\" }]\n\
             watch_mode = ",
        )
        .unwrap();
        let (broken, error) = load_settings_or_fallback(dir.path());
        assert!(error.is_some());
        assert!(broken.trusted_clusters.is_empty());
        assert_eq!(of(&broken), Protection::Protected);
        assert_eq!(other(&broken), Protection::Protected);

        std::fs::write(dir.path().join(SETTINGS_FILE), "watch_mode = \"all\"\n").unwrap();
        let (valid, error) = load_settings_or_fallback(dir.path());
        assert_eq!(error, None);
        assert_eq!(of(&valid), Protection::Local);
        assert_eq!(other(&valid), Protection::Protected);
    }

    // covers UP-54: settings.toml as a symlink to a file that is gone (a dotfiles checkout not
    // mounted) is unreadable, not a fresh install, so local clusters stay protected.
    #[test]
    fn a_dangling_symlink_is_unreadable_not_missing() {
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(dir.path().join("gone.toml"), dir.path().join(SETTINGS_FILE))
            .unwrap();
        assert!(matches!(
            load_settings(dir.path()),
            Err(SettingsError::Read { .. })
        ));
        let (settings, error) = load_settings_or_fallback(dir.path());
        assert!(error.is_some());
        assert!(settings.protect_local_clusters);
        // State has no such stake, but reads the same way.
        std::os::unix::fs::symlink(dir.path().join("gone2.toml"), dir.path().join(STATE_FILE))
            .unwrap();
        assert!(load_state(dir.path()).is_err());
    }

    // covers UP-54: a misspelt key is ignored like any unknown one, so it is named in the log.
    #[test]
    fn misspelt_keys_are_found_and_new_ones_are_not() {
        let table: toml::Table = toml::from_str(
            "protect_local_cluster = true\nprotect_locale_clusters = true\n\
             trusted_cluster = []\nwatch_mode = \"all\"\nsome_future_key = 3\npth = \"/bin\"\n",
        )
        .unwrap();
        let mut found = misspelled_keys(&table);
        found.sort();
        assert_eq!(
            found,
            [
                ("protect_local_cluster".to_owned(), "protect_local_clusters"),
                (
                    "protect_locale_clusters".to_owned(),
                    "protect_local_clusters"
                ),
                ("trusted_cluster".to_owned(), "trusted_clusters"),
            ]
        );
        assert_eq!(edit_distance("kitten", "sitting"), 3);
        assert_eq!(edit_distance("", "abc"), 3);
    }

    #[test]
    fn sidebar_pins_round_trip_in_order_and_keep_other_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SETTINGS_FILE);
        let other = "future = 7\n[cluster_names]\nprod = 'Production'\n";
        std::fs::write(&path, other).unwrap();
        let pin = |name, on| {
            set_pinned_cluster(dir.path(), name, on)
                .unwrap()
                .pinned_clusters
        };
        assert!(pin("absent", false).is_empty());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), other);
        assert_eq!(pin("removed", true), ["removed"]);
        assert_eq!(pin("prod", true), ["removed", "prod"]);
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(pin("removed", true), ["removed", "prod"]);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        let table: toml::Table = toml::from_str(&text).unwrap();
        assert_eq!(table["future"].as_integer(), Some(7));
        assert_eq!(table["cluster_names"]["prod"].as_str(), Some("Production"));
        let table: toml::Table = toml::from_str(&text).unwrap();
        assert_eq!(table["pinned_clusters"].as_array().unwrap().len(), 2);
        assert_eq!(
            load_settings(dir.path()).unwrap().pinned_clusters,
            ["removed", "prod"]
        );
        assert_eq!(pin("prod", false), ["removed"]);
        assert_eq!(pin("prod", false), ["removed"]);
    }

    #[test]
    fn malformed_sidebar_pins_leave_other_settings_readable() {
        let dir = tempfile::tempdir().unwrap();
        for (value, names) in [("42", vec![]), ("['prod', 42]", vec!["prod"])] {
            let text = format!("appearance = 'dark'\npinned_clusters = {value}\n");
            std::fs::write(dir.path().join(SETTINGS_FILE), text).unwrap();
            let settings = load_settings(dir.path()).unwrap();
            assert_eq!(settings.appearance, Appearance::Dark);
            assert_eq!(settings.pinned_clusters, names);
        }
    }

    // covers UP-55
    // covers UP-01, UP-90: a custom name lives in settings.toml, keyed by context.
    #[test]
    fn cluster_names_round_trip_and_keep_other_keys() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(SETTINGS_FILE), "watch_mode = \"on_view\"\n").unwrap();
        let context = "arn:aws:eks:eu-west-1:123456789012:cluster/example";
        let s = set_cluster_name(dir.path(), context, Some("  main ")).unwrap();
        assert_eq!(s.cluster_names[context], "main");
        assert_eq!(s.watch_mode, WatchMode::OnView);
        assert_eq!(load_settings(dir.path()).unwrap(), s);
        assert!(set_cluster_name(dir.path(), context, Some("a\u{202e}b")).is_err());
        assert_eq!(
            load_settings(dir.path()).unwrap(),
            s,
            "a refused name changes nothing"
        );
        // Taken in the file meanwhile, in any case: refused, and the other name stays.
        assert!(set_cluster_name(dir.path(), "other", Some("MAIN")).is_err());
        assert_eq!(load_settings(dir.path()).unwrap(), s);
        let s = set_cluster_name(dir.path(), context, None).unwrap();
        assert!(s.cluster_names.is_empty());
        let text = std::fs::read_to_string(dir.path().join(SETTINGS_FILE)).unwrap();
        assert!(!text.contains("cluster_names"), "{text}");
    }

    // covers UP-01: separators and look-alike letters collide when a name is set.
    #[test]
    fn a_look_alike_cluster_name_is_refused_when_set() {
        let dir = tempfile::tempdir().unwrap();
        let s = set_cluster_name(dir.path(), "a", Some("prod-eu")).unwrap();
        for name in ["prod_eu", "PROD EU", "pr\u{43e}d-eu", "\u{ff50}rod-eu"] {
            assert!(
                set_cluster_name(dir.path(), "b", Some(name)).is_err(),
                "{name}"
            );
            assert_eq!(load_settings(dir.path()).unwrap(), s, "{name}");
        }
        // Its own name may be kept or re-cased.
        let s = set_cluster_name(dir.path(), "a", Some("prod-eu")).unwrap();
        assert_eq!(s.cluster_names["a"], "prod-eu");
        let s = set_cluster_name(dir.path(), "a", Some("Prod_EU")).unwrap();
        assert_eq!(s.cluster_names["a"], "Prod_EU");
        // A non-Latin name that collides with nothing is fine.
        let s = set_cluster_name(dir.path(), "b", Some("север")).unwrap();
        assert_eq!(s.cluster_names["b"], "север");
    }

    // covers UP-01: a saved name counts as it is shown, trimmed.
    #[test]
    fn saved_names_are_compared_as_they_are_shown() {
        let dir = tempfile::tempdir().unwrap();
        let text = "[cluster_names]\na = \"prod \"\nb = \"prod-\"\n";
        std::fs::write(dir.path().join(SETTINGS_FILE), text).unwrap();
        // Would make two names that are shown apart collide.
        assert!(set_cluster_name(dir.path(), "a", Some("prod-")).is_err());
        assert!(set_cluster_name(dir.path(), "c", Some("prod")).is_err());
        assert_eq!(
            std::fs::read_to_string(dir.path().join(SETTINGS_FILE)).unwrap(),
            text
        );
    }

    // covers UP-01: a file from before the stricter check loads as it is.
    #[test]
    fn saved_names_that_collide_load_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SETTINGS_FILE);
        let text = "[cluster_names]\na = \"prod-eu\"\nb = \"prod_eu\"\nc = \"pr\u{43e}d-eu\"\n";
        std::fs::write(&path, text).unwrap();

        let s = load_settings(dir.path()).unwrap();
        assert_eq!(s.cluster_names["a"], "prod-eu");
        assert_eq!(s.cluster_names["b"], "prod_eu");
        assert_eq!(s.cluster_names["c"], "pr\u{43e}d-eu");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            text,
            "not rewritten"
        );

        let shown = crate::display::ClusterNames::new(["a", "b", "c"], &s.cluster_names);
        for context in ["a", "b", "c"] {
            assert_eq!(shown.of(context), context);
        }

        // A cluster in the pair can still save its own name, and the others are left alone.
        let s = set_cluster_name(dir.path(), "a", Some("PROD-EU")).unwrap();
        assert_eq!(s.cluster_names["a"], "PROD-EU");
        assert_eq!(s.cluster_names["b"], "prod_eu");
        assert_eq!(s.cluster_names["c"], "pr\u{43e}d-eu");
    }

    #[test]
    fn set_trusted_round_trips_and_keeps_other_keys() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(SETTINGS_FILE),
            "protect_local_clusters = true\nfuture = 1\n",
        )
        .unwrap();
        let s = set_trusted(dir.path(), "a", Some("https://a")).unwrap();
        assert!(s.trust("a", Some("https://a")).is_trusted());
        let s = set_trusted(dir.path(), "a", Some("https://a2")).unwrap();
        assert_eq!(s.trusted_clusters, vec![ClusterPin::new("a", "https://a2")]);
        let s = set_trusted(dir.path(), "a", None).unwrap();
        assert_eq!(s.trust("a", Some("https://a2")), TrustState::NotTrusted);
        assert!(s.protect_local_clusters);
        let loaded = load_settings(dir.path()).unwrap();
        assert_eq!(loaded, s);
        let raw = std::fs::read_to_string(dir.path().join(SETTINGS_FILE)).unwrap();
        assert!(raw.contains("future"));
    }

    #[test]
    fn state_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let state = State {
            cluster_order: vec!["b".into(), "a".into()],
            pinned_clusters: ["a".to_owned()].into(),
            last_views: [("kind-dev".to_owned(), "deployments.apps".to_owned())].into(),
            panes: PaneWidths {
                clusters: Some(180),
                navigation: None,
                detail: Some(520),
                dock: Some(300),
                ..Default::default()
            },
            ..Default::default()
        };
        save_state(dir.path(), &state).unwrap();
        assert_eq!(load_state(dir.path()).unwrap(), state);
    }

    #[test]
    fn old_revision_preferences_round_trip_and_are_omitted_when_empty() {
        let dir = tempfile::tempdir().unwrap();
        let defaults = State::default();
        save_state(dir.path(), &defaults).unwrap();
        let text = std::fs::read_to_string(dir.path().join(STATE_FILE)).unwrap();
        assert!(!text.contains("show_old_revisions"), "{text}");
        assert!(
            load_state(dir.path())
                .unwrap()
                .show_old_revisions
                .is_empty()
        );

        let state = State {
            show_old_revisions: [
                "kind-dev".to_owned(),
                "arn:aws:eks:eu-north-1:123456789012:cluster/payments".to_owned(),
            ]
            .into(),
            ..defaults
        };
        save_state(dir.path(), &state).unwrap();
        assert_eq!(load_state(dir.path()).unwrap(), state);
    }

    // covers UP-25
    #[test]
    fn a_cluster_alert_choice_overrides_the_global_one_at_its_server() {
        const SERVER: &str = "https://prod.example:6443";
        let dir = tempfile::tempdir().unwrap();
        let on = set_cluster_alerts(dir.path(), "prod", SERVER, Some(true)).unwrap();
        assert!(on.alerts_on("prod", Some("https://prod.example:6443/")));
        assert!(!on.alerts_on("prod", Some("https://other.example:6443")));
        assert!(!on.alerts_on("prod", None));
        assert!(!on.alerts_on("dev", Some(SERVER)));

        set_desktop_notifications(dir.path(), true).unwrap();
        let off = set_cluster_alerts(dir.path(), "prod", SERVER, Some(false)).unwrap();
        assert_eq!(off.cluster_alerts.len(), 1);
        assert!(!off.alerts_on("prod", Some(SERVER)));
        assert!(off.alerts_on("prod", Some("https://other.example:6443")));
        assert!(off.alerts_on("dev", Some(SERVER)));
        assert_eq!(load_settings(dir.path()).unwrap(), off);

        let cleared = set_cluster_alerts(dir.path(), "prod", SERVER, None).unwrap();
        assert!(cleared.cluster_alerts.is_empty());
        assert!(cleared.alerts_on("prod", Some(SERVER)));
    }

    // covers UP-111: off by default, on only at the exact server it was turned on for, and the
    // choice survives a reload.
    #[test]
    fn automatic_recording_round_trips_pinned_to_its_exact_server() {
        const SERVER: &str = "https://prod.example:6443";
        let dir = tempfile::tempdir().unwrap();
        assert!(!Settings::default().auto_record("prod", Some(SERVER)));
        let on = set_auto_record(dir.path(), "prod", Some(SERVER)).unwrap();
        assert!(on.auto_record("prod", Some(SERVER)));
        assert!(!on.auto_record("prod", Some("https://prod.example:6443/")));
        assert!(!on.auto_record("prod", Some("https://other.example:6443")));
        assert!(!on.auto_record("prod", None));
        assert!(!on.auto_record("dev", Some(SERVER)));
        assert_eq!(load_settings(dir.path()).unwrap(), on);

        let moved = set_auto_record(dir.path(), "prod", Some("https://other.example")).unwrap();
        assert_eq!(moved.auto_record_clusters.len(), 1, "one entry per context");
        assert!(!moved.auto_record("prod", Some(SERVER)));

        let off = set_auto_record(dir.path(), "prod", None).unwrap();
        assert!(off.auto_record_clusters.is_empty());
        assert_eq!(load_settings(dir.path()).unwrap(), off);

        // A malformed entry is off and never makes the file unreadable; Settings in force while
        // the file can't be read record nothing.
        std::fs::write(
            dir.path().join(SETTINGS_FILE),
            "[[auto_record_clusters]]\ncontext = \"prod\"\n",
        )
        .unwrap();
        assert!(
            load_settings(dir.path())
                .unwrap()
                .auto_record_clusters
                .is_empty()
        );
        let mut kept = Settings::default();
        put_auto_record(&mut kept.auto_record_clusters, "prod", Some(SERVER));
        assert!(
            kept.clone()
                .unreadable_fallback()
                .auto_record_clusters
                .is_empty()
        );
        let write = SettingsWrite::AutoRecord {
            context: "prod".into(),
            server: Some(SERVER.into()),
        };
        assert!(write.holds_in(&kept));
        assert_eq!(write.field().key(), "auto_record_clusters.prod");
    }

    #[test]
    fn malformed_cluster_alerts_are_no_choice() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(SETTINGS_FILE),
            "desktop_notifications = true\n[[cluster_alerts]]\ncontext = \"prod\"\n",
        )
        .unwrap();
        let settings = load_settings(dir.path()).unwrap();
        assert!(settings.cluster_alerts.is_empty());
        assert!(settings.alerts_on("prod", Some("https://prod.example:6443")));
    }

    #[test]
    fn desktop_notifications_round_trip_the_three_states() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(Settings::default().desktop_notifications, None);
        assert_eq!(
            load_settings(dir.path()).unwrap().desktop_notifications,
            None
        );
        std::fs::write(dir.path().join(SETTINGS_FILE), "appearance = \"dark\"\n").unwrap();
        assert_eq!(
            load_settings(dir.path()).unwrap().desktop_notifications,
            None
        );
        assert_eq!(
            set_desktop_notifications(dir.path(), true)
                .unwrap()
                .desktop_notifications,
            Some(true)
        );
        assert_eq!(
            load_settings(dir.path()).unwrap().desktop_notifications,
            Some(true)
        );
        assert_eq!(
            set_desktop_notifications(dir.path(), false)
                .unwrap()
                .desktop_notifications,
            Some(false)
        );
        assert_eq!(
            load_settings(dir.path()).unwrap().desktop_notifications,
            Some(false)
        );
    }

    #[test]
    fn global_alerts_follow_the_choice_then_the_watched_clusters() {
        use GlobalAlerts::{Off, On, OnBecauseWatched};
        assert_eq!(GlobalAlerts::of(None, false), Off);
        assert_eq!(GlobalAlerts::of(None, true), OnBecauseWatched);
        assert_eq!(GlobalAlerts::of(Some(true), false), On);
        assert_eq!(GlobalAlerts::of(Some(true), true), On);
        assert_eq!(GlobalAlerts::of(Some(false), true), Off);
        assert_eq!(GlobalAlerts::of(Some(false), false), Off);
        assert!(OnBecauseWatched.is_on() && On.is_on() && !Off.is_on());
        assert_eq!(
            OnBecauseWatched.label(),
            "On (because clusters are watched)"
        );
    }

    #[test]
    fn a_kept_watching_cluster_turns_unchosen_alerts_on() {
        let mut settings: Settings = toml::from_str(
            "[[watched_clusters]]\ncontext = \"prod\"\nserver = \"https://prod.example:6443\"\n",
        )
        .unwrap();
        assert_eq!(settings.global_alerts(), GlobalAlerts::OnBecauseWatched);
        assert!(settings.alerts_on("other", Some("https://o.example")));
        // The watches in effect decide, so a session-only watch counts and a saved one switched
        // off for the session does not.
        assert!(!settings.alerts_on_while("other", Some("https://o.example"), false));
        assert!(Settings::default().alerts_on_while("other", Some("https://o.example"), true));
        settings.desktop_notifications = Some(false);
        assert!(!settings.alerts_on("prod", Some("https://prod.example:6443")));
        settings.cluster_alerts.push(ClusterAlerts {
            context: "prod".into(),
            server: "https://prod.example:6443".into(),
            enabled: true,
        });
        assert!(settings.alerts_on("prod", Some("https://prod.example:6443")));
    }

    #[test]
    fn watch_mode_is_written_globally_and_per_cluster() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(SETTINGS_FILE), "future_key = 1\n").unwrap();
        let s = set_watch_mode(dir.path(), None, Some(WatchMode::OnView)).unwrap();
        assert_eq!(s.watch_mode, WatchMode::OnView);
        let s = set_watch_mode(dir.path(), Some("big"), Some(WatchMode::All)).unwrap();
        assert_eq!(s.watch_mode_for("big"), WatchMode::All);
        assert_eq!(s.watch_mode_for("other"), WatchMode::OnView);
        let s = set_watch_mode(dir.path(), Some("big"), None).unwrap();
        assert_eq!(s.watch_mode_for("big"), WatchMode::OnView);
        let loaded = load_settings(dir.path()).unwrap();
        assert_eq!(loaded, s);
        let text = std::fs::read_to_string(dir.path().join(SETTINGS_FILE)).unwrap();
        assert!(text.contains("future_key"), "unknown keys survive: {text}");
    }

    #[test]
    fn list_widths_round_trip_per_cluster_and_kind_with_eks_context_names() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = State::default();
        let arn = "arn:aws:eks:eu-north-1:123456789012:cluster/payments";
        for (cluster, kind, name) in [
            ("kind-dev", "pods", 40),
            (arn, "pods", 55),
            (arn, "widgets.example.com", 33),
        ] {
            state.list_widths.entry(cluster.into()).or_default().insert(
                kind.into(),
                [
                    ("flint:name".to_owned(), name),
                    ("server:Ready".to_owned(), 7),
                ]
                .into(),
            );
        }
        save_state(dir.path(), &state).unwrap();
        assert_eq!(load_state(dir.path()).unwrap(), state);
        let text = std::fs::read_to_string(dir.path().join(STATE_FILE)).unwrap();
        assert!(text.contains("server:Ready"), "{text}");
        // A state saved with no widths leaves the table out.
        save_state(dir.path(), &State::default()).unwrap();
        let text = std::fs::read_to_string(dir.path().join(STATE_FILE)).unwrap();
        assert!(!text.contains("list_widths"), "{text}");
    }

    #[test]
    fn list_sorts_round_trip_per_cluster_and_kind() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = State::default();
        let sort = ListSort {
            column: "server:Restarts".into(),
            descending: true,
        };
        state
            .list_sorts
            .entry("kind-dev".into())
            .or_default()
            .insert("pods".into(), sort);
        // An EKS context name: colons and slashes in the table key.
        let arn = "arn:aws:eks:eu-north-1:123456789012:cluster/payments";
        state.list_sorts.entry(arn.into()).or_default().insert(
            "widgets.example.com".into(),
            ListSort {
                column: "server:Phase".into(),
                descending: true,
            },
        );
        state
            .list_sorts
            .entry("kind-dev".into())
            .or_default()
            .insert(
                "deployments.apps".into(),
                ListSort {
                    column: "flint:age".into(),
                    descending: false,
                },
            );
        save_state(dir.path(), &state).unwrap();
        assert_eq!(load_state(dir.path()).unwrap(), state);
        let text = std::fs::read_to_string(dir.path().join(STATE_FILE)).unwrap();
        assert!(text.contains("server:Restarts"), "{text}");
        // `descending` may be left out.
        std::fs::write(
            dir.path().join(STATE_FILE),
            "[list_sorts.a]\npods = { column = \"flint:name\" }\n",
        )
        .unwrap();
        let loaded = load_state(dir.path()).unwrap();
        assert!(!loaded.list_sorts["a"]["pods"].descending);
    }

    /// Pins that would be in effect if the file were taken at its word, followed by `tail`. The
    /// retired `ai_exposed_clusters` stays in it: a key this version ignores.
    fn pinned_file(tail: &str) -> String {
        format!(
            r#"protect_local_clusters = false
appearance = "dark"

[[ai_exposed_clusters]]
context = "staging"
server = "https://staging.example:6443"

[[trusted_clusters]]
context = "staging"
server = "https://staging.example:6443"

{tail}
"#
        )
    }

    /// Every setter, each returning whether it failed.
    fn setter_results(dir: &Path) -> Vec<(&'static str, bool)> {
        let server = "https://staging.example:6443";
        vec![
            ("set_trusted", set_trusted(dir, "staging", None).is_err()),
            (
                "set_watch_mode",
                set_watch_mode(dir, None, Some(WatchMode::All)).is_err(),
            ),
            (
                "set_cluster_name",
                set_cluster_name(dir, "staging", Some("name")).is_err(),
            ),
            (
                "set_pinned_cluster",
                set_pinned_cluster(dir, "staging", true).is_err(),
            ),
            (
                "set_cluster_tag",
                set_cluster_tag(dir, "staging", server, Some(ClusterTag::Blue)).is_err(),
            ),
            (
                "set_cluster_alerts",
                set_cluster_alerts(dir, "staging", server, Some(true)).is_err(),
            ),
            (
                "set_appearance",
                set_appearance(dir, Appearance::Light).is_err(),
            ),
            (
                "set_log_buffer_lines",
                set_log_buffer_lines(dir, 5000).is_err(),
            ),
            ("set_log_buffer_mib", set_log_buffer_mib(dir, 8).is_err()),
            ("set_log_total_mib", set_log_total_mib(dir, 64).is_err()),
            (
                "set_kubeconfig_paths",
                set_kubeconfig_paths(dir, &[PathBuf::from("/k")]).is_err(),
            ),
            (
                "set_path_override",
                set_path_override(dir, Some("/bin")).is_err(),
            ),
            (
                "set_protect_local_clusters",
                // Confirmed over the file as it loads now, if it does.
                set_protect_local_clusters(
                    dir,
                    false,
                    load_settings(dir).ok().map(|s| SettingsRevision::of(&s)),
                )
                .is_err(),
            ),
        ]
    }

    #[test]
    fn a_file_that_cannot_be_edited_is_unreadable() {
        for tail in [
            "future = 9223372036854775808",
            "[future]\nnested = 9223372036854775808",
            "[future.deeper]\nlist = [1, 9223372036854775808]",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(SETTINGS_FILE);
            let text = pinned_file(tail);
            std::fs::write(&path, &text).unwrap();
            assert!(toml::from_str::<toml::Table>(&text).is_err(), "{tail}");

            assert!(
                matches!(load_settings(dir.path()), Err(SettingsError::Parse { .. })),
                "{tail}"
            );
            let (settings, reason) = load_settings_or_fallback(dir.path());
            assert_eq!(settings, Settings::default().unreadable_fallback());
            assert!(settings.trusted_clusters.is_empty());
            assert!(settings.protect_local_clusters);
            let reason = reason.expect("the reason is shown");
            assert!(!reason.contains("9223372036854775808"), "{reason}");

            for (setter, failed) in setter_results(dir.path()) {
                assert!(failed, "{setter} on {tail}");
                assert_eq!(
                    std::fs::read(&path).unwrap(),
                    text.as_bytes(),
                    "{setter} on {tail}"
                );
            }
        }
    }

    #[test]
    fn files_readable_both_ways_load_unchanged() {
        let largest = i64::MAX;
        for tail in [
            String::new(),
            "future = 1".to_owned(),
            format!("future = {largest}\nbelow = {}", i64::MIN),
            "created = 2026-11-22T10:30:00Z\nday = 2026-11-22\nat = 10:30:00\nlocal = 2026-11-22T10:30:00.5".to_owned(),
            "[future.deeper.still]\nratio = 1.5\non = true\nlist = [1, 2, 3]".to_owned(),
            "[[future]]\nname = \"a\"\n[[future]]\nname = \"b\"\n[future.inner]\nn = 2".to_owned(),
            "[cluster_names]\nstaging = \"Staging\"\n[cluster_watch_mode]\nstaging = \"all\"".to_owned(),
            "[[cluster_tags]]\ncontext = \"staging\"\nserver = \"https://staging.example:6443\"\ntag = \"blue\"\nfuture = 2026-11-22".to_owned(),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let text = pinned_file(&tail);
            std::fs::write(dir.path().join(SETTINGS_FILE), &text).unwrap();
            toml::from_str::<toml::Table>(&text).unwrap();
            let typed: Settings = toml::from_str(&text).unwrap();

            let loaded = load_settings(dir.path()).unwrap();
            assert_eq!(loaded, typed, "{tail}");
            assert_eq!(loaded.trusted_clusters.len(), 1, "{tail}");
            assert!(!loaded.protect_local_clusters, "{tail}");
            assert_eq!(load_settings_or_fallback(dir.path()), (typed, None));
            for (setter, failed) in setter_results(dir.path()) {
                assert!(!failed, "{setter} on {tail}");
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let text = format!(
            "log_buffer_lines = {max}\nlog_buffer_mib = {max}\nlog_total_mib = {max}\n",
            max = u32::MAX
        );
        std::fs::write(dir.path().join(SETTINGS_FILE), &text).unwrap();
        let loaded = load_settings(dir.path()).unwrap();
        assert_eq!(loaded, toml::from_str::<Settings>(&text).unwrap());
        assert_eq!(loaded.log_buffer_lines, u32::MAX);
        assert_eq!(loaded.log_buffer_mib, u32::MAX);
        assert_eq!(loaded.log_total_mib, u32::MAX);
    }

    #[cfg(unix)]
    #[test]
    fn a_save_through_a_dangling_symlink_keeps_the_link() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("dotfiles.toml");
        let link = dir.path().join(SETTINGS_FILE);
        std::os::unix::fs::symlink(&target, &link).unwrap();

        for (setter, failed) in setter_results(dir.path()) {
            assert!(failed, "{setter}");
            assert_eq!(std::fs::read_link(&link).unwrap(), target, "{setter}");
            assert!(!target.exists(), "{setter}");
        }
        // The target can vanish after the file was read, too.
        assert!(matches!(
            write_atomic(&link, "appearance = \"light\"\n", DanglingLink::Keep),
            Err(SettingsError::Write { .. })
        ));
        assert_eq!(std::fs::read_link(&link).unwrap(), target);
        assert!(!target.exists());
        let leftovers = std::fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(leftovers, 1, "only the link remains");

        // Once the target is back, the link still leads to it and saves go through it.
        std::fs::write(&target, "protect_local_clusters = true\n").unwrap();
        assert!(load_settings(dir.path()).unwrap().protect_local_clusters);
        set_appearance(dir.path(), Appearance::Light).unwrap();
        assert_eq!(std::fs::read_link(&link).unwrap(), target);
        let saved: Settings = toml::from_str(&std::fs::read_to_string(&target).unwrap()).unwrap();
        assert!(saved.protect_local_clusters);
        assert_eq!(saved.appearance, Appearance::Light);
    }

    #[test]
    fn a_save_creates_a_missing_settings_file() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("not-yet").join("config");
        set_appearance(&config, Appearance::Light).unwrap();
        assert_eq!(
            load_settings(&config).unwrap().appearance,
            Appearance::Light
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_config_dir_behind_a_dangling_link_is_unreadable() {
        let root = tempfile::tempdir().unwrap();
        let gone = root.path().join("gone");
        let link = root.path().join("config");
        std::os::unix::fs::symlink(&gone, &link).unwrap();
        let chained = root.path().join("chained");
        std::os::unix::fs::symlink(&link, &chained).unwrap();

        for dir in [link.clone(), chained, link.join("nested").join("flint")] {
            assert!(
                matches!(load_settings(&dir), Err(SettingsError::Read { .. })),
                "{}",
                dir.display()
            );
            let (settings, reason) = load_settings_or_fallback(&dir);
            assert_eq!(settings, Settings::default().unreadable_fallback());
            assert!(reason.is_some(), "{}", dir.display());
            for (setter, failed) in setter_results(&dir) {
                assert!(failed, "{setter} on {}", dir.display());
            }
            assert_eq!(std::fs::read_link(&link).unwrap(), gone);
            assert!(!gone.exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_config_dir_or_file_is_a_first_run() {
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("not-yet").join("flint");
        assert_eq!(
            load_settings_or_fallback(&missing),
            (Settings::default(), None)
        );

        // A link to a directory that exists, with no settings file in it yet.
        let real = root.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = root.path().join("config");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(
            load_settings_or_fallback(&link),
            (Settings::default(), None)
        );
        assert_eq!(
            load_settings_or_fallback(&link.join("not-yet")),
            (Settings::default(), None)
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_state_save_replaces_a_dangling_link() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("gone-state.toml");
        let link = dir.path().join(STATE_FILE);
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let mut state = State::default();
        state
            .namespace_filters
            .insert("kind-dev".into(), vec!["demo".into()]);
        save_state(dir.path(), &state).unwrap();

        assert!(link.symlink_metadata().unwrap().file_type().is_file());
        assert!(!target.exists());
        assert_eq!(load_state(dir.path()).unwrap(), state);
    }

    #[test]
    fn a_file_that_does_not_load_is_not_edited() {
        let pinned = pinned_file("");
        for text in [
            pinned.replace("appearance = \"dark\"", "appearance = 'purple'"),
            format!("watch_mode = 'sometimes'\n{pinned}"),
            format!("log_buffer_lines = -1\n{pinned}"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(SETTINGS_FILE);
            std::fs::write(&path, &text).unwrap();
            assert!(load_settings(dir.path()).is_err(), "{text}");

            for (setter, failed) in setter_results(dir.path()) {
                assert!(failed, "{setter} on {text}");
                assert_eq!(
                    std::fs::read(&path).unwrap(),
                    text.as_bytes(),
                    "{setter} on {text}"
                );
            }
        }
    }

    #[test]
    fn typed_and_table_parsing_use_the_given_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SETTINGS_FILE);
        std::fs::write(
            &path,
            "appearance = \"light\"\nfuture = 9223372036854775808\n",
        )
        .unwrap();

        let (settings, table) =
            parse_settings("appearance = \"dark\"\nfuture = 1\n", &path).unwrap();
        assert_eq!(settings.appearance, Appearance::Dark);
        assert_eq!(table["appearance"].as_str(), Some("dark"));
        assert_eq!(table["future"].as_integer(), Some(1));

        // The text alone decides: what is on disk, valid or not, plays no part.
        std::fs::write(&path, "appearance = \"light\"\n").unwrap();
        assert!(matches!(
            parse_settings("future = 9223372036854775808\n", &path),
            Err(SettingsError::Parse { .. })
        ));
        std::fs::remove_file(&path).unwrap();
        let (settings, _) = parse_settings("appearance = \"dark\"\n", &path).unwrap();
        assert_eq!(settings.appearance, Appearance::Dark);
    }

    #[test]
    fn namespace_filters_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = State::default();
        state
            .namespace_filters
            .insert("kind-dev".into(), vec!["demo".into(), "kube-system".into()]);
        save_state(dir.path(), &state).unwrap();
        assert_eq!(load_state(dir.path()).unwrap(), state);
    }
}
