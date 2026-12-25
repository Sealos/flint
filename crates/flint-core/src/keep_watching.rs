//! Which clusters are kept watched in the background, and what running their sign-in was agreed
//! to (ADR-0012).
//!
//! An entry in the settings names a context at its exact server. Agreement to run an exec plugin
//! is a seal over the whole definition the person confirmed. Any change to the context, its user
//! or its cluster entry breaks it. The seal also names the program the command resolved to when
//! it was given, by path and by a digest of its contents: once the command would run another
//! file, or the same file changed, it is void.
//!
//! The seal given for the saved choice is saved with the cluster's entry ([`SavedSignIn`], #1016),
//! so a restart runs the plugin without asking again. At launch it is read back only if it still
//! seals the definition the files give then and the program still resolves to the same file with
//! the same contents; anything else voids it, and the cluster asks once more.
//!
//! It is a per-cluster toggle, off by default. Turning it on starts from a [`PluginOffer`], which
//! the core makes for the definition the toggle showed. Approving it gives a [`PluginApproval`]
//! the core accepts once.

use std::ffi::{OsStr, OsString};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kube::config::{AuthInfo, ExecConfig, Kubeconfig, NamedCluster};
use ring::rand::{SecureRandom as _, SystemRandom};
use ring::{digest, hmac};
use serde::{Deserialize, Serialize};

use crate::credential::CredentialSource;
use crate::env_path::app_path;

/// The most clusters that can be watched, one feed each: what a trend store holds.
pub const MAX_WATCHED_CLUSTERS: usize = crate::metrics_trend::MAX_CLUSTERS;

/// The refusal when [`MAX_WATCHED_CLUSTERS`] are already watched.
pub fn too_many_watched() -> String {
    format!("Flint can keep watching at most {MAX_WATCHED_CLUSTERS} clusters. Turn one off first.")
}

/// How keeping a cluster set's members watched went ([`crate::CoreHandle::watch_set`], #1067):
/// the members whose entries were written, in one settings write, and those refused.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SetWatchOutcome {
    /// Members now saved as kept watching.
    pub saved: Vec<crate::ClusterId>,
    /// Members refused one by one, and why: changed since the set opened, turned off since the
    /// request, or one Flint can't keep watching now.
    pub refused: Vec<(crate::ClusterId, String)>,
    /// Why nothing was written for the members that passed, if so: the cap, or `settings.toml`
    /// can't be written. Then none of them is saved.
    pub not_written: Option<String>,
}

const SALT_BYTES: usize = 16;

/// A cluster kept watched in the background.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchedCluster {
    pub context: String,
    /// The exact API server it was turned on for, with its proxy if it has one
    /// ([`crate::kubeconfig::ContextInfo::grant_server`]).
    pub server: String,
    /// The background sign-in consent given for this entry, if any (#1016). Only the core writes
    /// it, after the person turned the toggle on for the saved choice.
    #[serde(
        default,
        deserialize_with = "readable_sign_in",
        skip_serializing_if = "Option::is_none"
    )]
    pub sign_in: Option<SavedSignIn>,
}

/// A saved background sign-in this version can't read is none: the entry stays on, and the
/// cluster asks for its sign-in again.
fn readable_sign_in<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<SavedSignIn>, D::Error> {
    Ok(toml::Value::deserialize(deserializer)?.try_into().ok())
}

impl WatchedCluster {
    /// An entry for `context` on `server`, without a saved background sign-in.
    pub fn new(context: impl Into<String>, server: impl Into<String>) -> Self {
        WatchedCluster {
            context: context.into(),
            server: server.into(),
            sign_in: None,
        }
    }

    /// Its API server, without the proxy it is reached through.
    pub fn api_server(&self) -> &str {
        crate::connection::proxy::server_of_grant(&self.server)
    }

    /// Whether both name the same context on the same route, whatever their saved sign-ins.
    pub fn same_route(&self, other: &WatchedCluster) -> bool {
        self.context == other.context && self.server == other.server
    }
}

/// A background sign-in consent as saved with its keep-watching entry (#1016): the same binding
/// as the one held in memory. It holds no part of the definition, only a keyed digest of it, and
/// is read back at launch only while the definition, the program's path and its contents are
/// still the ones agreed to.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SavedSignIn {
    /// The random key of the seal, in hex.
    pub salt: String,
    /// HMAC-SHA256 under `salt` of the context's whole definition (the context, its user entry and
    /// its cluster entry), in hex.
    pub seal: String,
    /// The absolute path of the program the command resolved to.
    pub program: String,
    /// The SHA-256 of that program's contents, in hex.
    pub sha256: String,
}

impl std::fmt::Debug for SavedSignIn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The path stays out of logs, as for the consent in memory.
        f.debug_struct("SavedSignIn").finish_non_exhaustive()
    }
}

fn to_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

/// The bytes `text` spells in lowercase hex, if it is exactly `N` of them.
fn from_hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    let digits = text.as_bytes();
    if digits.len() != N * 2 {
        return None;
    }
    let value = |digit: u8| match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        _ => None,
    };
    let mut bytes = [0u8; N];
    let (pairs, _) = digits.as_chunks::<2>();
    for (byte, [high, low]) in bytes.iter_mut().zip(pairs) {
        *byte = (value(*high)? << 4) | value(*low)?;
    }
    Some(bytes)
}

/// Turning keep watching on from the Settings view ([`crate::settings::SettingsWrite::KeepWatching`]):
/// the entry to save, the definition it was asked on, and the consent its background sign-in
/// switch gave, if any. The core refuses it if the context no longer has exactly that definition
/// and server, as it refuses the overview's toggle. Without `sign_in` it never lets an exec
/// plugin run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeepWatchingOn {
    /// The exact API server, as [`WatchedCluster::server`].
    pub server: String,
    /// The [`KeepWatchView::definition`] it was turned on over.
    pub definition: u64,
    /// The Settings row's background sign-in switch, turned on
    /// ([`CoreHandle::offer_settings_sign_in`](crate::CoreHandle::offer_settings_sign_in)). The
    /// core gives the consent in the same save that writes the entry, and only while the
    /// definition and the program it runs are still the ones the offer sealed; otherwise it
    /// refuses the whole save. Never written to the file.
    pub sign_in: Option<PluginApproval>,
}

/// The entries of `watched_clusters` this version can read. One it can't is left out, and never
/// makes the settings file unreadable, which would also drop every trust and keep-watching pin.
pub(crate) fn readable_watched<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<WatchedCluster>, D::Error> {
    Ok(watched_entries(toml::Value::deserialize(deserializer)?))
}

/// The readable entries of a `watched_clusters` value.
pub(crate) fn watched_entries(value: toml::Value) -> Vec<WatchedCluster> {
    let toml::Value::Array(entries) = value else {
        return Vec::new();
    };
    entries
        .into_iter()
        .filter_map(|entry| entry.try_into().ok())
        .collect()
}

/// Agreement to run one exact definition. Never shown; saved only as a [`SavedSignIn`].
pub(crate) struct PluginConsent {
    salt: [u8; SALT_BYTES],
    seal: Vec<u8>,
    /// The program the definition's command ran when this was given.
    binary: Arc<PluginBinary>,
    /// Ended for good, by a confirmed change or by the person, whatever the files say later.
    void: Arc<AtomicBool>,
}

impl std::fmt::Debug for PluginConsent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginConsent").finish_non_exhaustive()
    }
}

impl PluginConsent {
    /// A seal over `definition` and the program its command runs now, or `None` if the system
    /// has no randomness to give or that program can't be found and opened. The program's
    /// contents are read off the caller's thread: they are bound to the file as it is now, and a
    /// file that changes before they are read ends this.
    pub(crate) fn seal(definition: &PluginDefinition) -> Option<Self> {
        Self::seal_under(definition, app_path().as_deref())
    }

    /// [`Self::seal`] with `path_var` as the app's own `PATH`.
    fn seal_under(definition: &PluginDefinition, path_var: Option<&OsStr>) -> Option<Self> {
        let binary = PluginBinary::found(definition.program.resolve(path_var)?)?;
        let mut salt = [0u8; SALT_BYTES];
        SystemRandom::new().fill(&mut salt).ok()?;
        let key = hmac::Key::new(hmac::HMAC_SHA256, &salt);
        let seal = hmac::sign(&key, &definition.canonical).as_ref().to_vec();
        let consent = PluginConsent {
            salt,
            seal,
            binary: Arc::new(binary),
            void: Arc::new(AtomicBool::new(false)),
        };
        consent.read_in_background();
        Some(consent)
    }

    /// The consent `saved` records, if it seals exactly `definition` and the definition's command
    /// still resolves to the program saved, whose contents still have the digest saved. Reads
    /// the program in full, so it runs off the manager's loop. `None` for anything it can't
    /// confirm.
    pub(crate) fn restore(definition: &PluginDefinition, saved: &SavedSignIn) -> Option<Self> {
        Self::restore_under(definition, saved, app_path().as_deref())
    }

    /// [`Self::restore`] with `path_var` as the app's own `PATH`.
    fn restore_under(
        definition: &PluginDefinition,
        saved: &SavedSignIn,
        path_var: Option<&OsStr>,
    ) -> Option<Self> {
        let salt = from_hex::<SALT_BYTES>(&saved.salt)?;
        let seal = from_hex::<32>(&saved.seal)?;
        let agreed = from_hex::<32>(&saved.sha256)?;
        let key = hmac::Key::new(hmac::HMAC_SHA256, &salt);
        hmac::verify(&key, &definition.canonical, &seal).ok()?;
        let path = definition.program.resolve(path_var)?;
        if path.as_os_str() != OsStr::new(&saved.program) {
            return None;
        }
        let (digest, stamp) = digest_of(&path)?;
        if digest.as_ref() != agreed {
            return None;
        }
        Some(PluginConsent {
            salt,
            seal: seal.to_vec(),
            binary: Arc::new(PluginBinary {
                path,
                state: Mutex::new(BinaryState {
                    digest: Some(digest),
                    checked: stamp.clone(),
                    looked: None,
                    reading: false,
                }),
                sealed: stamp,
            }),
            void: Arc::new(AtomicBool::new(false)),
        })
    }

    /// What saves this with its keep-watching entry, if it is still in force: the program is read
    /// in full if its agreed contents are not known yet, so it runs off the manager's loop. A
    /// program that changed since this was given ends it, and gives nothing to save; so does a
    /// path that is not UTF-8, which a settings file can't hold.
    pub(crate) fn saved(&self) -> Option<SavedSignIn> {
        if self.is_void() {
            return None;
        }
        if !self.binary.verify(&self.binary.path) {
            self.end();
            return None;
        }
        let digest = self.binary.state.lock().ok()?.digest?;
        Some(SavedSignIn {
            salt: to_hex(&self.salt),
            seal: to_hex(&self.seal),
            program: self.binary.path.to_str()?.to_owned(),
            sha256: to_hex(digest.as_ref()),
        })
    }

    /// Whether this is in force for exactly `definition`, whose command still runs the same
    /// program with the same contents, read in full if they may have changed. Blocks on the
    /// file, so it runs off the manager's loop: asked before each unattended start. Another
    /// program, a changed or missing one ends this for good: undoing that brings nothing back.
    pub(crate) fn verify(&self, definition: &PluginDefinition) -> bool {
        self.verify_under(definition, app_path().as_deref())
    }

    /// [`Self::verify`] with `path_var` as the app's own `PATH`.
    fn verify_under(&self, definition: &PluginDefinition, path_var: Option<&OsStr>) -> bool {
        if !self.sealed_over(definition) {
            return false;
        }
        let same = definition
            .program
            .resolve(path_var)
            .is_some_and(|path| self.binary.verify(&path));
        if !same {
            self.end();
        }
        same
    }

    /// What a toggle shows: whether this still looks in force for `definition`. Never reads the
    /// program's contents and looks at the file at most once per [`LOOK_INTERVAL`], so it may lag
    /// behind a change; a file that may have changed is read in the background, and ends this if
    /// it did. Grants nothing by itself: each start asks [`Self::verify`] first.
    pub(crate) fn holds(&self, definition: &PluginDefinition) -> bool {
        self.holds_at(definition, app_path().as_deref(), Instant::now())
    }

    /// [`Self::holds`] with `path_var` as the app's own `PATH`, at `now`.
    fn holds_at(
        &self,
        definition: &PluginDefinition,
        path_var: Option<&OsStr>,
        now: Instant,
    ) -> bool {
        if !self.sealed_over(definition) {
            return false;
        }
        match self
            .binary
            .look(now, || definition.program.resolve(path_var))
        {
            Look::Same => true,
            Look::Unsure => {
                self.read_in_background();
                true
            }
            Look::Changed => {
                self.end();
                false
            }
        }
    }

    /// Whether this is in force and was sealed over exactly `definition`.
    fn sealed_over(&self, definition: &PluginDefinition) -> bool {
        if self.is_void() {
            return false;
        }
        let key = hmac::Key::new(hmac::HMAC_SHA256, &self.salt);
        hmac::verify(&key, &definition.canonical, &self.seal).is_ok()
    }

    fn end(&self) {
        // The path and digest stay out of the log.
        tracing::debug!("background sign-in consent ended: the plugin program changed");
        self.void();
    }

    /// Reads the program on a thread of its own, unless that is already under way, and ends this
    /// if its contents are not the ones agreed to. If no thread can start, the next
    /// [`Self::verify`] reads them.
    fn read_in_background(&self) {
        if !self.binary.start_reading() {
            return;
        }
        let (binary, void) = (Arc::clone(&self.binary), Arc::clone(&self.void));
        let spawned = std::thread::Builder::new()
            .name("plugin-digest".to_owned())
            .spawn(move || {
                if !binary.verify(&binary.path) {
                    tracing::debug!("background sign-in consent ended: the plugin program changed");
                    void.store(true, Ordering::SeqCst);
                }
                binary.done_reading();
            });
        if spawned.is_err() {
            self.binary.done_reading();
        }
    }

    /// Ends this for good. Takes effect at once, from any thread.
    pub(crate) fn void(&self) {
        self.void.store(true, Ordering::SeqCst);
    }

    pub(crate) fn is_void(&self) -> bool {
        self.void.load(Ordering::SeqCst)
    }
}

/// How long what a toggle shows of a plugin program stands before the file is looked at again.
const LOOK_INTERVAL: Duration = Duration::from_secs(2);

/// What a look at a plugin program found, without reading its contents.
#[derive(Debug, PartialEq, Eq)]
enum Look {
    Same,
    /// The same file, which may have new contents: only reading them tells.
    Unsure,
    /// Another file, or none, or one whose agreed contents were never read and can't be now.
    Changed,
}

/// The program a plugin's command resolved to, and what its contents were agreed to be.
struct PluginBinary {
    path: PathBuf,
    /// The file when consent was given. The contents agreed to are the ones it had then.
    sealed: FileStamp,
    state: Mutex<BinaryState>,
}

struct BinaryState {
    /// The SHA-256 of the contents agreed to, once read.
    digest: Option<digest::Digest>,
    /// The file as it was when its contents last matched, so an unchanged one is not read again.
    checked: FileStamp,
    /// When a toggle last looked at the file and found it unchanged.
    looked: Option<Instant>,
    /// A background read is under way.
    reading: bool,
}

impl PluginBinary {
    /// The program at `path`, if it can be opened, bound to the file as it is now.
    fn found(path: PathBuf) -> Option<Self> {
        let file = std::fs::File::open(&path).ok()?;
        let sealed = FileStamp::of(&file.metadata().ok()?);
        Some(PluginBinary {
            path,
            state: Mutex::new(BinaryState {
                digest: None,
                checked: sealed.clone(),
                looked: None,
                reading: false,
            }),
            sealed,
        })
    }

    /// Whether `path` is this program with the contents agreed to, read in full unless the file
    /// is exactly as it was when they last matched.
    fn verify(&self, path: &Path) -> bool {
        if path != self.path {
            return false;
        }
        let Ok(now) = std::fs::metadata(path).map(|meta| FileStamp::of(&meta)) else {
            return false;
        };
        {
            let Ok(state) = self.state.lock() else {
                return false;
            };
            if state.digest.is_some() && state.checked == now {
                return true;
            }
        }
        // No lock is held while the file is read, so a toggle's look never waits for it.
        let Some((digest, stamp)) = digest_of(path) else {
            return false;
        };
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        match state.digest {
            Some(agreed) if agreed.as_ref() != digest.as_ref() => return false,
            Some(_) => {}
            // The first read: the contents are the agreed ones only if the file is as it was.
            None if stamp != self.sealed => return false,
            None => state.digest = Some(digest),
        }
        state.checked = stamp;
        true
    }

    /// Looks at the file `resolve` finds, at most once per [`LOOK_INTERVAL`], without reading it.
    fn look(&self, now: Instant, resolve: impl FnOnce() -> Option<PathBuf>) -> Look {
        let recent = self.state.lock().is_ok_and(|state| {
            state
                .looked
                .is_some_and(|at| now.saturating_duration_since(at) < LOOK_INTERVAL)
        });
        if recent {
            return Look::Same;
        }
        if resolve().as_deref() != Some(self.path.as_path()) {
            return Look::Changed;
        }
        let Ok(stamp) = std::fs::metadata(&self.path).map(|meta| FileStamp::of(&meta)) else {
            return Look::Changed;
        };
        let Ok(mut state) = self.state.lock() else {
            return Look::Changed;
        };
        if stamp == state.checked {
            state.looked = Some(now);
            Look::Same
        } else if state.digest.is_none() {
            // Changed before its contents were read: what was agreed to can't be known now.
            Look::Changed
        } else {
            state.looked = Some(now);
            Look::Unsure
        }
    }

    /// Marks a background read as under way, unless one already is.
    fn start_reading(&self) -> bool {
        self.state
            .lock()
            .is_ok_and(|mut state| !std::mem::replace(&mut state.reading, true))
    }

    fn done_reading(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.reading = false;
        }
    }
}

/// What tells a file's contents may have changed without reading them.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<std::time::SystemTime>,
    device: u64,
    inode: u64,
    changed: (i64, i64),
}

impl FileStamp {
    fn of(meta: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt as _;
        FileStamp {
            len: meta.len(),
            modified: meta.modified().ok(),
            device: meta.dev(),
            inode: meta.ino(),
            changed: (meta.ctime(), meta.ctime_nsec()),
        }
    }
}

/// The SHA-256 of the file at `path` and its stamp, or `None` if it can't be read or changed
/// while it was.
fn digest_of(path: &Path) -> Option<(digest::Digest, FileStamp)> {
    let mut file = std::fs::File::open(path).ok()?;
    let before = FileStamp::of(&file.metadata().ok()?);
    let mut context = digest::Context::new(&digest::SHA256);
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).ok()?;
        if read == 0 {
            break;
        }
        context.update(&buffer[..read]);
    }
    let after = FileStamp::of(&std::fs::metadata(path).ok()?);
    (after == before).then(|| (context.finish(), before))
}

/// An exec plugin's command as it is started: its program, and the `PATH` the plugin gets.
struct PluginProgram {
    command: String,
    /// The `PATH` its `env` sets, if it does.
    path_var: Option<OsString>,
    /// Its `dropEnv` removes `PATH`, after its `env` is applied, as when it is started.
    drops_path: bool,
}

impl PluginProgram {
    /// The absolute path of the file the command runs when the app's own `PATH` is `path_var`.
    /// A command with a slash is a path. Otherwise it is searched for as `execvp` does in the
    /// plugin's environment: the `PATH` in its `env` wins over the app's, and the first file
    /// this process may execute is the one. Without a `PATH`, `execvp` searches a default that
    /// differs between systems, so nothing is resolved.
    fn resolve(&self, path_var: Option<&OsStr>) -> Option<PathBuf> {
        let found = self
            .candidates(path_var)?
            .into_iter()
            .find(|path| executable(path))?;
        std::path::absolute(found).ok()
    }

    /// The files the command may run, in the order `execvp` tries them when the app's own `PATH`
    /// is `path_var`: the path it names, or its name in each directory of the `PATH` it is
    /// searched on. `None` when that search can't be told ([`Self::resolve`]).
    fn candidates(&self, path_var: Option<&OsStr>) -> Option<Vec<PathBuf>> {
        if self.command.contains('/') {
            return Some(vec![PathBuf::from(&self.command)]);
        }
        if self.drops_path {
            return None;
        }
        let search = self.path_var.as_deref().or(path_var)?;
        Some(
            std::env::split_paths(search)
                .map(|dir| dir.join(&self.command))
                .collect(),
        )
    }
}

/// Whether `path` is a file this process may execute, as `execvp` decides when it searches:
/// one it may not is skipped for the next directory.
fn executable(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt as _;
    let Ok(name) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `name` is a NUL-terminated string that outlives the call.
    let allowed = unsafe { libc::access(name.as_ptr(), libc::X_OK) } == 0;
    allowed && std::fs::metadata(path).is_ok_and(|meta| meta.is_file())
}

/// What identifies one offer. Random, so it can't be worked out from anything shown.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct OfferTicket([u8; SALT_BYTES]);

impl OfferTicket {
    /// A new ticket, or `None` if the system has no randomness to give.
    pub(crate) fn new() -> Option<Self> {
        let mut ticket = [0u8; SALT_BYTES];
        SystemRandom::new().fill(&mut ticket).ok()?;
        Some(OfferTicket(ticket))
    }
}

/// A key for this run of the app, under which a view names the exact definition it shows.
pub(crate) struct ViewKey(hmac::Key);

impl ViewKey {
    /// A new key, or `None` if the system has no randomness to give.
    pub(crate) fn new() -> Option<Self> {
        let mut key = [0u8; SALT_BYTES];
        SystemRandom::new().fill(&mut key).ok()?;
        Some(ViewKey(hmac::Key::new(hmac::HMAC_SHA256, &key)))
    }

    /// What names `definition` in a view. Says nothing of it, and differs after any change.
    pub(crate) fn name(&self, definition: &PluginDefinition) -> u64 {
        self.tag(&definition.canonical)
    }

    /// What names the credential `definition` signs in with, for grouping clusters that share it.
    pub(crate) fn credential(&self, definition: &PluginDefinition) -> SharedCredential {
        SharedCredential {
            source: self.tag(&definition.source),
            execution: self.tag(&definition.execution),
        }
    }

    fn tag(&self, bytes: &[u8]) -> u64 {
        let tag = hmac::sign(&self.0, bytes);
        let mut name = [0u8; 8];
        name.copy_from_slice(&tag.as_ref()[..8]);
        u64::from_le_bytes(name)
    }
}

/// One turn of a cluster's background sign-in toggle to on, for the definition it showed, from
/// [`CoreHandle::offer_keep_watching`](crate::CoreHandle::offer_keep_watching).
pub struct PluginOffer {
    pub(crate) context: String,
    pub(crate) ticket: OfferTicket,
}

impl std::fmt::Debug for PluginOffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginOffer")
            .field("context", &self.context)
            .finish_non_exhaustive()
    }
}

impl PluginOffer {
    /// The person turned the toggle on. Call this only from that toggle's click handler.
    pub fn approve(self) -> PluginApproval {
        PluginApproval {
            context: self.context,
            ticket: self.ticket,
        }
    }
}

/// A confirmed [`PluginOffer`], for [`Command::ApproveKeepWatching`](crate::Command). The core
/// accepts it once, and only while the definition is the one the offer showed.
#[derive(Clone, PartialEq, Eq)]
pub struct PluginApproval {
    pub(crate) context: String,
    pub(crate) ticket: OfferTicket,
}

impl std::fmt::Debug for PluginApproval {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginApproval")
            .field("context", &self.context)
            .finish_non_exhaustive()
    }
}

/// How a context signs in, for whether it can be watched in the background.
#[derive(Debug)]
pub(crate) enum SignIn {
    /// Runs nothing: a certificate, a token or a token file.
    Static,
    Plugin(PluginDefinition),
    /// An auth provider's command, which cannot be stopped once it runs: never in the background.
    Provider,
    /// The context or its user can't be resolved.
    Unknown,
}

/// A context's exec plugin definition.
pub(crate) struct PluginDefinition {
    /// What the confirmation names.
    pub(crate) command: String,
    /// What it runs.
    program: PluginProgram,
    /// The named context and its user and cluster entries, in a stable form. Holds credentials, so
    /// it never leaves this struct except through a seal.
    canonical: Vec<u8>,
    /// What the program is run with, whichever context asks: the whole user entry's contents,
    /// and the cluster entry where the program is told of it ([`execution_of`]). Holds
    /// credentials, as `canonical` does.
    execution: Vec<u8>,
    /// `execution` without what only names the cluster a token is for ([`source_of`]).
    source: Vec<u8>,
}

impl std::fmt::Debug for PluginDefinition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginDefinition")
            .field("command", &self.command)
            .finish_non_exhaustive()
    }
}

/// Why a plugin's program surely can't be started ([`PluginDefinition::program_problem`]).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ProgramProblem {
    /// No file at the path it names, or none on the `PATH` it is searched on.
    Missing,
    /// A file is there, the first one its search finds, but this process may not execute it.
    NotExecutable,
    /// Only a directory is there: at the path it names, or wherever its search looks.
    Directory,
}

impl PluginDefinition {
    /// Why its program surely can't be started, or `None` when it can, or when that can't be
    /// told (its `PATH` dropped, or none). It only tells why: it is `Some` exactly when its
    /// search is known and nothing resolves ([`PluginProgram::resolve`]).
    pub(crate) fn program_problem(&self) -> Option<ProgramProblem> {
        self.program_problem_under(app_path().as_deref())
    }

    /// [`Self::program_problem`] with `path_var` as the app's own `PATH`.
    fn program_problem_under(&self, path_var: Option<&OsStr>) -> Option<ProgramProblem> {
        let candidates = self.program.candidates(path_var)?;
        if self.program.resolve(path_var).is_some() {
            return None;
        }
        let kinds: Vec<_> = candidates
            .iter()
            .filter_map(|path| std::fs::metadata(path).ok())
            .map(|meta| meta.is_dir())
            .collect();
        Some(if kinds.contains(&false) {
            ProgramProblem::NotExecutable
        } else if kinds.is_empty() {
            ProgramProblem::Missing
        } else {
            ProgramProblem::Directory
        })
    }

    /// The command as the kubeconfig sets it, for an error to name by its file name only
    /// ([`crate::redact::command_name`]).
    pub(crate) fn program_command(&self) -> &str {
        &self.program.command
    }
}

/// How `context` in `kubeconfig` signs in.
pub(crate) fn sign_in_of(kubeconfig: &Kubeconfig, context: &str) -> SignIn {
    let Some(entry) = kubeconfig
        .contexts
        .iter()
        .find(|named| named.name == context)
        .and_then(|named| named.context.as_ref())
    else {
        return SignIn::Unknown;
    };
    let Some(user) = &entry.user else {
        return SignIn::Static;
    };
    let Some(auth) = kubeconfig
        .auth_infos
        .iter()
        .find(|named| &named.name == user)
        .and_then(|named| named.auth_info.as_ref())
    else {
        return SignIn::Unknown;
    };
    match CredentialSource::of(auth) {
        CredentialSource::AuthProvider => SignIn::Provider,
        CredentialSource::Plugin => {
            let cluster = kubeconfig
                .clusters
                .iter()
                .find(|named| named.name == entry.cluster);
            let Ok(mut value) = serde_json::to_value((context, entry, user, auth, cluster)) else {
                return SignIn::Unknown;
            };
            // Exec `env` items are maps, serialized in a different order at each load.
            value.sort_all_objects();
            match (shown_command(auth), plugin_program(auth)) {
                (Some(command), Some(program)) => SignIn::Plugin(PluginDefinition {
                    command,
                    program,
                    canonical: value.to_string().into_bytes(),
                    execution: match execution_of(auth, cluster) {
                        Some(execution) => execution,
                        None => return SignIn::Unknown,
                    },
                    source: match source_of(auth) {
                        Some(source) => source,
                        None => return SignIn::Unknown,
                    },
                }),
                _ => SignIn::Unknown,
            }
        }
        CredentialSource::Definition | CredentialSource::TokenFile(_) => SignIn::Static,
    }
}

/// `value` in a stable form.
fn stable(value: impl Serialize) -> Option<Vec<u8>> {
    let mut value = serde_json::to_value(value).ok()?;
    // Exec `env` items are maps, serialized in a different order at each load.
    value.sort_all_objects();
    Some(value.to_string().into_bytes())
}

/// What running `auth`'s plugin for `cluster` is, whichever context asks: every field of the user
/// entry, the impersonated identity included, the cluster's `proxy-url`, which a plugin can be
/// given in its environment ([`crate::connection::proxy::plugin_setting_variables`]), and the
/// whole cluster entry when the plugin is told of it. Two contexts give the same bytes only if
/// their runs are the same.
fn execution_of(auth: &AuthInfo, cluster: Option<&NamedCluster>) -> Option<Vec<u8>> {
    let told = auth.exec.as_ref()?.provide_cluster_info;
    let proxy = cluster
        .and_then(|named| named.cluster.as_ref())
        .and_then(|cluster| cluster.proxy_url.as_deref());
    stable((auth, proxy, cluster.filter(|_| told)))
}

/// Arguments that name the cluster a token is for, not the account it comes from.
const CLUSTER_ARGS: [&str; 2] = ["--cluster-name", "--cluster-id"];

/// The credential source behind `auth`: its whole entry without the values of [`CLUSTER_ARGS`], so
/// `aws eks get-token` for two clusters of one profile is one source. It only groups clusters on
/// screen: consent goes by [`execution_of`].
fn source_of(auth: &AuthInfo) -> Option<Vec<u8>> {
    let mut auth = auth.clone();
    let exec = auth.exec.as_mut()?;
    let mut names_cluster = false;
    for arg in exec.args.iter_mut().flatten() {
        if std::mem::take(&mut names_cluster) {
            arg.clear();
        } else if let Some((name, _)) = arg.split_once('=') {
            if CLUSTER_ARGS.contains(&name) {
                *arg = name.to_owned();
            }
        } else {
            names_cluster = CLUSTER_ARGS.contains(&arg.as_str());
        }
    }
    stable(auth)
}

/// The plugin's program as written, and its arguments with anything that looks secret hidden.
fn shown_command(auth: &AuthInfo) -> Option<String> {
    let exec = auth.exec.as_ref()?;
    let program = exec.command.as_deref()?.trim();
    let args = exec.args.iter().flatten().map(String::as_str);
    (!program.is_empty()).then(|| command_line(program.to_owned(), args))
}

/// `program`, and `args` with anything that looks secret hidden.
fn command_line<'a>(program: String, args: impl Iterator<Item = &'a str>) -> String {
    let mut parts = vec![program];
    let mut hide_next = false;
    for arg in args {
        if std::mem::take(&mut hide_next) {
            parts.push("[hidden]".to_owned());
            continue;
        }
        match arg.split_once('=') {
            Some((name, _)) if secret_name(name) => parts.push(format!("{name}=[hidden]")),
            Some(_) => parts.push(arg.to_owned()),
            None => {
                hide_next = arg.starts_with('-') && secret_name(arg);
                parts.push(arg.to_owned());
            }
        }
    }
    parts.join(" ")
}

/// The command signing in to a context runs, as far as it may be shown.
pub(crate) struct SignInCommand {
    /// The program as written, in quotes if it starts or ends with a space, and its arguments,
    /// with anything that looks secret hidden.
    pub(crate) line: String,
    /// The program's file name alone, if it can be told ([`crate::redact::command_name`]).
    pub(crate) program: Option<String>,
    /// The names of the environment variables the user entry sets for it, never their values.
    pub(crate) variables: Vec<String>,
}

impl SignInCommand {
    /// `None` for an empty name alone, which runs nothing. One of spaces is a name like any other.
    fn of<'a>(
        name: &str,
        args: impl Iterator<Item = &'a str>,
        variables: Vec<String>,
    ) -> Option<Self> {
        let program = match name {
            "" => return None,
            name if name.trim() == name => name.to_owned(),
            name => format!("\"{name}\""),
        };
        Some(SignInCommand {
            line: command_line(program, args),
            program: crate::redact::command_name(name),
            variables,
        })
    }
}

/// The command signing in to `context` runs: its exec plugin's, or its auth provider's. `None` if
/// connecting would run nothing: another credential, an incomplete entry, or a provider that kube
/// as built here refuses or takes a token from.
pub(crate) fn sign_in_command(kubeconfig: &Kubeconfig, context: &str) -> Option<SignInCommand> {
    let auth = crate::cluster::user_of(kubeconfig, context)?;
    match CredentialSource::of(auth) {
        CredentialSource::Plugin => {
            let exec = auth.exec.as_ref()?;
            let args = exec.args.iter().flatten().map(String::as_str);
            SignInCommand::of(exec.command.as_deref()?, args, set_variables(exec))
        }
        CredentialSource::AuthProvider => {
            let config = &auth.auth_provider.as_ref()?.config;
            // kube's `token_from_gcp_provider`: an `id-token` is used as it is. An `access-token`
            // is until it expires, and then the command runs, unless the expiry can't be read.
            let unreadable = config.contains_key("access-token")
                && config
                    .get("expiry")
                    .is_some_and(|expiry| expiry.parse::<jiff::Timestamp>().is_err());
            let gcp = auth.auth_provider.as_ref()?.name == "gcp";
            if !gcp || config.contains_key("id-token") || unreadable {
                return None;
            }
            let args = config.get("cmd-args").map_or("", String::as_str);
            SignInCommand::of(config.get("cmd-path")?, args.split_whitespace(), Vec::new())
        }
        CredentialSource::Definition | CredentialSource::TokenFile(_) => None,
    }
}

/// The names of the variables `exec` sets, each once and in the entry's order. Nothing from a `=`
/// on is part of a name: it would be a value.
fn set_variables(exec: &ExecConfig) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for item in exec.env.iter().flatten() {
        let name = item.get("name").and_then(|name| name.split('=').next());
        if let Some(name) = name.filter(|name| !name.is_empty())
            && !names.iter().any(|known| known == name)
        {
            names.push(name.to_owned());
        }
    }
    names
}

/// The program as the plugin is started with it, and the `PATH` its `env` sets, if it does.
fn plugin_program(auth: &AuthInfo) -> Option<PluginProgram> {
    exec_program(auth.exec.as_ref()?)
}

/// The absolute path of the file `exec`'s command runs, found as the consent finds it
/// ([`PluginProgram::resolve`]), if it can be.
pub(crate) fn resolved_program(exec: &ExecConfig) -> Option<PathBuf> {
    exec_program(exec)?.resolve(app_path().as_deref())
}

/// [`plugin_program`] of `exec`.
fn exec_program(exec: &ExecConfig) -> Option<PluginProgram> {
    let path_var = exec.env.iter().flatten().rev().find_map(|item| {
        (item.get("name").map(String::as_str) == Some("PATH"))
            .then(|| item.get("value").map(OsString::from))
            .flatten()
    });
    let drops_path = exec.drop_env.iter().flatten().any(|name| name == "PATH");
    Some(PluginProgram {
        command: exec.command.clone()?,
        path_var,
        drops_path,
    })
}

fn secret_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    ["token", "secret", "password", "passwd", "credential", "key"]
        .iter()
        .any(|word| name.contains(word))
}

/// How long a background sign-in may take, its wait for its turn included (ADR-0022). A
/// command still running then most likely waits for a person, on a browser sign-in nobody sees:
/// it is ended, and the cluster needs a sign-in.
pub const BACKGROUND_SIGN_IN_DEADLINE: Duration = Duration::from_secs(20);

/// What a cluster's toggle says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeepWatching {
    Off,
    Watching,
    /// Stopped after a failure, until the person acts.
    SignInNeeded,
    /// Its sign-in has no agreement for this definition, because it changed, its program changed,
    /// or none was given: nothing runs until it is confirmed again.
    NeedsConfirming,
    /// A kubeconfig file that can't be read could change its definition. It resumes by itself.
    Paused,
}

/// A cluster's background sign-in toggle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackgroundSignIn {
    /// Its credential runs nothing, so there is no toggle.
    NotNeeded,
    /// Shown disabled: an auth provider, or a user Flint can't read.
    Unavailable,
    Off,
    On,
}

/// A cluster's toggles, and what turning them on would agree to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeepWatchView {
    pub status: KeepWatching,
    /// It needs a sign-in because its background sign-in did not finish within
    /// [`BACKGROUND_SIGN_IN_DEADLINE`]: the sign-in may need a browser.
    pub may_need_browser: bool,
    /// Its background connection waits for its first turn to connect this run, behind other
    /// clusters' connections: nothing has tried to reach it yet, so it is not unreachable.
    pub waiting_turn: bool,
    /// Its kept feed is up on the slot and definition it was started for, and may run: selecting
    /// the cluster reads that feed at once, while the slot connects for writes alone.
    pub feed_up: bool,
    /// Why its latest background connection failed, while it is kept watching with no feed up:
    /// safe to show ([`crate::SafeErrorText`]). Cleared once a feed comes up.
    pub connect_failure: Option<crate::SafeErrorText>,
    /// When that connection is tried again, while it waits to. `None` while it is being tried.
    pub retry_at: Option<std::time::Instant>,
    pub sign_in: BackgroundSignIn,
    /// The command the background sign-in toggle names, when the credential is an exec plugin.
    pub command: Option<String>,
    /// Names the exact plugin definition on show. Turning the toggle on sends it back, so a click
    /// made on a definition that has changed since grants nothing.
    pub shown_sign_in: Option<u64>,
    /// The definition this view describes. Turning on a credential that runs nothing sends it
    /// back, so a request made on a definition that has changed since is refused. It is not
    /// consent to run a plugin, which takes a [`PluginApproval`].
    pub definition: Option<u64>,
    /// Why it cannot be turned on, if so.
    pub refusal: Option<String>,
    /// The choice made for the running session only, if one is: `Some(true)` on, `Some(false)`
    /// off. While set it wins over [`Self::saved`], and it ends when the app quits or the saved
    /// choice is used again ([`SessionKeepWatching::UseSaved`]).
    pub session: Option<bool>,
    /// Whether keep watching is saved on: what a restart goes back to.
    pub saved: bool,
    /// The route it is kept watching for, with its proxy ([`WatchedCluster::server`]): the
    /// session's choice's when one is on, else the saved entry's. `None` while it is not kept.
    pub route: Option<String>,
    /// The route a connection to it takes now, with its proxy, kept or not. A choice for the
    /// session sends it back ([`SessionKeepWatching`]), so one sent before a proxy change and
    /// handled after it is refused.
    pub grant_route: Option<String>,
    /// Which other clusters sign in with the same credential, when it is an exec plugin.
    pub credential: Option<SharedCredential>,
}

/// Names the credential an exec plugin signs in with, for this run of the app. Says nothing of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SharedCredential {
    /// The same for clusters whose plugin runs differ only in the cluster they name: what
    /// clusters needing a sign-in are grouped by. Never what a consent goes by.
    pub source: u64,
    /// The same only for clusters whose plugin runs are the same in every part: command,
    /// arguments, environment (its cluster's proxy included) and identity. One click may ask for several clusters' runs only
    /// where this is the same ([`SignInAsk`]).
    pub execution: u64,
}

/// A watched cluster as its Sign in was drawn: anything changed since refuses the click.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignInTarget {
    pub cluster: crate::ClusterId,
    /// The API server shown.
    pub server: String,
    /// [`KeepWatchView::definition`].
    pub definition: Option<u64>,
    /// [`KeepWatchView::shown_sign_in`].
    pub shown: Option<u64>,
}

/// The sign-ins of several watched clusters, one after another
/// ([`CoreHandle::start_sign_ins`](crate::CoreHandle::start_sign_ins)).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignInQueueView {
    /// Names this queue, for a click or a Stop meant for it.
    pub id: u64,
    /// The cluster signing in now.
    pub running: Option<crate::ClusterId>,
    /// Those still to sign in, in order.
    pub waiting: Vec<crate::ClusterId>,
    /// What the queue waits for a click on, if it does: nothing runs until then.
    pub asks: Option<SignInAsk>,
    /// Those done with, in order.
    pub finished: Vec<(crate::ClusterId, SignInResult)>,
    /// Why it ended before its last cluster, if it did.
    pub stopped: Option<String>,
}

impl SignInQueueView {
    /// Whether it still has a cluster to sign in.
    pub fn live(&self) -> bool {
        self.running.is_some() || !self.waiting.is_empty()
    }
}

/// The next consent a sign-in queue needs: one run of `command` for each of `targets`, whose
/// [`SharedCredential::execution`] is the same.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignInAsk {
    pub command: String,
    pub targets: Vec<SignInTarget>,
    /// They were agreed to, but the click ran out of time before their turn came.
    pub again: bool,
}

/// How one cluster of a sign-in queue went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignInResult {
    /// It is connected and being read again.
    SignedIn,
    Failed,
    /// Its program ran and nothing asks for another sign-in, but the cluster could not be read,
    /// and why, as the app may show it.
    Unread(crate::cluster::SafeErrorText),
    /// It was passed over and nothing more ran for it, and why.
    Skipped(String),
}

/// What an approval of the background sign-in toggle is for (#962), named when its offer is asked
/// for ([`crate::CoreHandle::offer_keep_watching`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ApprovalOrigin {
    /// The saved choice: approving writes the cluster's entry, as the toggle always did, even
    /// while a choice for the session is set.
    #[default]
    Saved,
    /// The choice for the running session: held until the app quits, never written. Refused
    /// unless keep watching is on for the session.
    Session,
}

/// A keep-watching choice for the running session only (#962), over the saved one. It is never
/// written, so the next launch sees only the saved choice. Turning it on lets no
/// exec plugin run: that takes the background sign-in toggle, as for the saved choice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionKeepWatching {
    /// On until the app quits, over the [`KeepWatchView::definition`] and
    /// [`KeepWatchView::grant_route`] it was asked on.
    On { definition: u64, route: String },
    /// Off until the app quits, for the [`KeepWatchView::grant_route`] it was asked on.
    Off { route: Option<String> },
    /// Drops the session's choice: the saved one applies again.
    UseSaved,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(user: &str) -> String {
        format!(
            "apiVersion: v1\nkind: Config\nclusters:\n- name: c\n  cluster:\n    server: https://a.example\n\
             contexts:\n- name: dev\n  context:\n    cluster: c\n    user: u\nusers:\n- name: u\n  user:\n{user}"
        )
    }

    fn config(user: &str) -> Kubeconfig {
        Kubeconfig::from_yaml(&text(user)).expect("a kubeconfig")
    }

    /// An exec user running `command`.
    fn plugin(command: &str) -> String {
        format!(
            "    exec:\n      apiVersion: client.authentication.k8s.io/v1\n      command: {command}\n      args: [eks, get-token, --token, abc, --key=xyz]\n      env:\n      - name: AWS_PROFILE\n        value: prod\n"
        )
    }

    /// A directory holding executable fake plugin programs.
    struct Programs(tempfile::TempDir);

    impl Programs {
        fn new() -> Self {
            Programs(tempfile::tempdir().expect("a temp dir"))
        }

        /// Writes `dir/name` as an executable script printing `marker`, and returns its path.
        fn write(&self, dir: &str, name: &str, marker: &str) -> PathBuf {
            use std::os::unix::fs::PermissionsExt as _;
            let dir = self.0.path().join(dir);
            std::fs::create_dir_all(&dir).expect("a dir");
            let path = dir.join(name);
            std::fs::write(&path, format!("#!/bin/sh\necho {marker}\n")).expect("a script");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("executable");
            path
        }

        fn dir(&self, dir: &str) -> PathBuf {
            self.0.path().join(dir)
        }
    }

    /// A user running `/…/bin/aws`, with that program in place.
    fn absolute_plugin(programs: &Programs) -> String {
        plugin(programs.write("bin", "aws", "a").to_str().expect("utf-8"))
    }

    fn definition(kubeconfig: &Kubeconfig) -> PluginDefinition {
        match sign_in_of(kubeconfig, "dev") {
            SignIn::Plugin(definition) => definition,
            other => panic!("not a plugin: {other:?}"),
        }
    }

    #[test]
    fn the_command_is_named_with_secret_arguments_hidden() {
        assert_eq!(
            definition(&config(&plugin("/usr/bin/aws"))).command,
            "/usr/bin/aws eks get-token --token [hidden] --key=[hidden]"
        );
    }

    fn shared(user: &str, cluster: &str) -> SharedCredential {
        shared_through(user, cluster, "")
    }

    /// [`shared`] for a cluster with `proxy` as its `proxy-url`, if not empty.
    fn shared_through(user: &str, cluster: &str, proxy: &str) -> SharedCredential {
        let proxy = if proxy.is_empty() {
            String::new()
        } else {
            format!("    proxy-url: {proxy}\n")
        };
        let key = ViewKey(hmac::Key::new(hmac::HMAC_SHA256, b"one key"));
        let yaml = format!(
            "apiVersion: v1\nkind: Config\nclusters:\n- name: {cluster}\n  cluster:\n    \
             server: https://{cluster}.example\n{proxy}users:\n- name: {cluster}-user\n  user:\n{user}\
             contexts:\n- name: dev\n  context:\n    cluster: {cluster}\n    user: {cluster}-user\n"
        );
        key.credential(&definition(&Kubeconfig::from_yaml(&yaml).unwrap()))
    }

    // One click may ask for two clusters' runs only where `execution` is the same, so anything
    // the program or the identity depends on must tell them apart (#1306).
    #[test]
    fn only_identical_plugin_runs_share_an_execution() {
        let aws = plugin("/usr/bin/aws");
        let base = shared(&aws, "a");
        assert_eq!(
            base,
            shared(&aws, "b"),
            "the same run for another cluster, under another user name"
        );
        // With no proxy setting in use, the program can be given its cluster's own proxy.
        let through = |cluster, proxy| shared_through(&aws, cluster, proxy);
        let proxied = through("a", "http://one.example");
        assert_eq!(proxied, through("b", "http://one.example"));
        for other in [base, through("b", "http://two.example")] {
            assert_ne!(proxied.execution, other.execution, "its cluster's proxy");
            assert_eq!(proxied.source, other.source);
        }
        let told = format!("{aws}      provideClusterInfo: true\n");
        for (what, user, cluster) in [
            ("command", aws.replace("bin/aws", "bin/aws2"), "b"),
            ("argument", aws.replace("get-token,", "get-token, -v,"), "b"),
            ("hidden argument", aws.replace("xyz", "other"), "b"),
            ("environment", aws.replace("prod", "staging"), "b"),
            ("identity", format!("{aws}    as: admin\n"), "b"),
        ] {
            let other = shared(&user, cluster);
            assert_ne!(other.execution, base.execution, "{what}");
            assert_ne!(other.source, base.source, "{what}");
        }
        assert_ne!(
            shared(&told, "a").execution,
            shared(&told, "b").execution,
            "a program told of its cluster runs differently for each"
        );
        assert_eq!(shared(&told, "a").source, shared(&told, "b").source);
    }

    #[test]
    fn runs_that_differ_in_the_cluster_they_name_share_a_source_only() {
        let eks = |name: &str| {
            plugin("/usr/bin/aws").replace("get-token,", &format!("get-token, {name},"))
        };
        for (a, b) in [
            ("--cluster-name, one", "--cluster-name, two"),
            ("--cluster-name=one", "--cluster-name=two"),
            ("--cluster-id, one", "--cluster-id, two"),
        ] {
            let (a, b) = (shared(&eks(a), "a"), shared(&eks(b), "b"));
            assert_eq!(a.source, b.source);
            assert_ne!(a.execution, b.execution);
        }
        let named = |name: &str| shared(&eks(&format!("--profile, {name}")), "a").source;
        assert_ne!(named("one"), named("two"), "another account");
    }

    /// Waits until `consent`'s background read of its program is over.
    fn settled(consent: PluginConsent) -> PluginConsent {
        wait_for(|| !consent.binary.state.lock().expect("the state").reading);
        consent
    }

    fn wait_for(done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "timed out");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// The definition of `kubeconfig` with its exec plugin's `dropEnv` set to `names`, which no file can set.
    fn dropping(kubeconfig: &mut Kubeconfig, names: &[&str]) -> PluginDefinition {
        let exec = kubeconfig.auth_infos[0]
            .auth_info
            .as_mut()
            .and_then(|auth| auth.exec.as_mut())
            .expect("an exec user");
        exec.drop_env = Some(names.iter().map(|name| (*name).to_owned()).collect());
        definition(kubeconfig)
    }

    #[test]
    fn consent_is_void_on_every_definition_change() {
        let programs = Programs::new();
        let user = absolute_plugin(&programs);
        let base = config(&user);
        let consent = settled(PluginConsent::seal(&definition(&base)).expect("a seal"));
        assert!(consent.verify(&definition(&base)));
        assert!(consent.holds(&definition(&base)));
        let original = text(&user);
        let changed = |from: &str, to: &str| {
            assert!(original.contains(from), "{from} not in the fixture");
            let edited = Kubeconfig::from_yaml(&original.replace(from, to)).expect("a kubeconfig");
            assert!(!consent.holds(&definition(&edited)), "{from} -> {to}");
            assert!(!consent.verify(&definition(&edited)), "{from} -> {to}");
        };
        let first = programs.dir("bin").join("aws");
        let other = programs.write("other", "aws", "a");
        changed(
            first.to_str().expect("utf-8"),
            other.to_str().expect("utf-8"),
        );
        changed("get-token", "get-other");
        changed("AWS_PROFILE", "AWS_OTHER");
        changed("value: prod", "value: staging");
        changed("https://a.example", "https://b.example");
        changed("user: u\n", "user: u\n    namespace: other\n");
        let renamed = original
            .replace("user: u\n", "user: v\n")
            .replace("- name: u\n", "- name: v\n");
        let renamed = Kubeconfig::from_yaml(&renamed).expect("a kubeconfig");
        assert!(!consent.holds(&definition(&renamed)), "another user");
    }

    #[test]
    fn a_seal_shows_nothing_and_a_broken_one_never_holds() {
        let programs = Programs::new();
        let kubeconfig = config(&absolute_plugin(&programs));
        let found = definition(&kubeconfig);
        let consent = settled(PluginConsent::seal(&found).expect("a seal"));
        assert_eq!(format!("{consent:?}"), "PluginConsent { .. }");
        let broken = PluginConsent {
            salt: consent.salt,
            seal: vec![0; consent.seal.len()],
            binary: Arc::clone(&consent.binary),
            void: Arc::new(AtomicBool::new(false)),
        };
        assert!(!broken.holds(&found));
        assert!(!broken.verify(&found));
    }

    #[test]
    fn a_saved_consent_field_is_ignored() {
        let entry: WatchedCluster = toml::from_str(
            "context = \"dev\"\nserver = \"https://a.example\"\n\
             [plugin_consent]\nsalt = \"00\"\nseal = \"00\"\n",
        )
        .expect("an entry");
        let saved = toml::to_string(&entry).expect("toml");
        assert!(!saved.contains("plugin_consent"), "{saved}");
    }

    #[test]
    fn sign_in_kinds() {
        assert!(matches!(
            sign_in_of(&config("    token: abc\n"), "dev"),
            SignIn::Static
        ));
        assert!(matches!(
            sign_in_of(
                &config("    auth-provider:\n      name: oidc\n      config: {}\n"),
                "dev"
            ),
            SignIn::Provider
        ));
        assert!(matches!(
            sign_in_of(&config(&plugin("/usr/bin/aws")), "missing"),
            SignIn::Unknown
        ));
    }

    #[test]
    fn consent_holds_for_the_same_program_found_on_path() {
        let programs = Programs::new();
        programs.write("bin", "aws", "a");
        let path = programs.dir("bin").into_os_string();
        let found = definition(&config(&plugin("aws")));
        let consent = settled(PluginConsent::seal_under(&found, Some(&path)).expect("a seal"));
        assert!(consent.verify_under(&found, Some(&path)));
        assert!(
            consent.verify_under(&found, Some(&path)),
            "again, from the cache"
        );
        assert!(consent.holds_at(&found, Some(&path), Instant::now()));
        assert!(!consent.is_void());
    }

    #[test]
    fn consent_is_void_once_path_finds_another_program() {
        let programs = Programs::new();
        programs.write("first", "aws", "a");
        // The same contents elsewhere is still another program.
        programs.write("second", "aws", "a");
        let found = definition(&config(&plugin("aws")));
        let first = programs.dir("first").into_os_string();
        let both =
            std::env::join_paths([programs.dir("second"), programs.dir("first")]).expect("a PATH");
        let consent = settled(PluginConsent::seal_under(&found, Some(&first)).expect("a seal"));
        assert!(!consent.holds_at(&found, Some(&both), Instant::now()));
        assert!(consent.is_void());
        assert!(
            !consent.verify_under(&found, Some(&first)),
            "going back brings nothing back"
        );
    }

    #[test]
    fn a_path_in_the_plugin_env_is_the_one_searched() {
        let programs = Programs::new();
        programs.write("own", "aws", "a");
        programs.write("app", "aws", "b");
        let user = plugin("aws").replace(
            "      - name: AWS_PROFILE",
            &format!(
                "      - name: PATH\n        value: {}\n      - name: AWS_PROFILE",
                programs.dir("own").display()
            ),
        );
        let found = definition(&config(&user));
        let app = programs.dir("app").into_os_string();
        let consent = settled(PluginConsent::seal_under(&found, Some(&app)).expect("a seal"));
        assert_eq!(consent.binary.path, programs.dir("own").join("aws"));
        assert!(consent.verify_under(&found, None));
    }

    #[test]
    fn a_dropped_path_resolves_nothing() {
        // The plugin starts without `PATH`, so `execvp` searches a system default, not the
        // `PATH` in its `env` or the app's.
        let programs = Programs::new();
        programs.write("own", "aws", "a");
        let user = plugin("aws").replace(
            "      - name: AWS_PROFILE",
            &format!(
                "      - name: PATH\n        value: {}\n      - name: AWS_PROFILE",
                programs.dir("own").display()
            ),
        );
        let path = programs.dir("own").into_os_string();
        let mut kubeconfig = config(&user);
        let found = definition(&kubeconfig);
        let consent = settled(PluginConsent::seal_under(&found, Some(&path)).expect("a seal"));
        let dropped = dropping(&mut kubeconfig, &["PATH"]);
        assert!(PluginConsent::seal_under(&dropped, Some(&path)).is_none());
        // The definition's text is the same, but its program no longer resolves.
        assert!(!consent.verify_under(&dropped, Some(&path)));
        assert!(consent.is_void());
        // Another dropped variable, or a command with a slash, still resolves.
        let mut kubeconfig = config(&plugin("aws"));
        let other = dropping(&mut kubeconfig, &["HOME"]);
        assert!(PluginConsent::seal_under(&other, Some(&path)).is_some());
        let mut kubeconfig = config(&absolute_plugin(&programs));
        let absolute = dropping(&mut kubeconfig, &["PATH"]);
        assert!(PluginConsent::seal_under(&absolute, None).is_some());
    }

    #[test]
    fn a_program_this_process_may_not_execute_is_skipped() {
        use std::os::unix::fs::PermissionsExt as _;
        let programs = Programs::new();
        // Executable by group and others only: `execvp` skips it when this process owns it.
        let earlier = programs.write("earlier", "aws", "a");
        std::fs::set_permissions(&earlier, std::fs::Permissions::from_mode(0o611))
            .expect("permissions");
        programs.write("later", "aws", "a");
        if executable(&earlier) {
            // Root may execute it: nothing to skip.
            return;
        }
        let found = definition(&config(&plugin("aws")));
        let both =
            std::env::join_paths([programs.dir("earlier"), programs.dir("later")]).expect("a PATH");
        let consent = settled(PluginConsent::seal_under(&found, Some(&both)).expect("a seal"));
        assert_eq!(consent.binary.path, programs.dir("later").join("aws"));
        let only = programs.dir("earlier").into_os_string();
        assert!(PluginConsent::seal_under(&found, Some(&only)).is_none());
    }

    #[test]
    fn consent_is_void_once_the_program_changes() {
        let programs = Programs::new();
        let found = definition(&config(&absolute_plugin(&programs)));
        let consent = settled(PluginConsent::seal(&found).expect("a seal"));
        let path = consent.binary.path.clone();
        // A new stamp with the same contents is read again and still holds.
        let file = std::fs::File::options()
            .append(true)
            .open(&path)
            .expect("open");
        file.set_modified(std::time::SystemTime::UNIX_EPOCH)
            .expect("set the time");
        drop(file);
        assert!(consent.verify(&found), "same contents");
        programs.write("bin", "aws", "b");
        assert!(!consent.verify(&found));
        assert!(consent.is_void());
        programs.write("bin", "aws", "a");
        assert!(
            !consent.verify(&found),
            "undoing the change brings nothing back"
        );
        assert!(!consent.holds(&found));
    }

    #[test]
    fn the_toggle_may_lag_but_a_start_never_does() {
        let programs = Programs::new();
        let found = definition(&config(&absolute_plugin(&programs)));
        let consent = settled(PluginConsent::seal(&found).expect("a seal"));
        let start = Instant::now();
        assert!(consent.holds_at(&found, None, start));
        programs.write("bin", "aws", "b");
        // Within the interval the toggle shows what it last saw, without looking.
        assert!(consent.holds_at(&found, None, start));
        assert!(!consent.is_void());
        // A start always reads the file.
        assert!(!consent.verify(&found));
        assert!(consent.is_void());
    }

    #[test]
    fn the_toggle_reads_a_changed_program_in_the_background() {
        let programs = Programs::new();
        let found = definition(&config(&absolute_plugin(&programs)));
        let consent = settled(PluginConsent::seal(&found).expect("a seal"));
        programs.write("bin", "aws", "b");
        // The file changed: the look does not read it, and the toggle lags until the read ends.
        assert!(consent.holds_at(&found, None, Instant::now()));
        wait_for(|| consent.is_void());
        assert!(!consent.holds(&found));
    }

    #[test]
    fn a_program_changed_before_it_was_read_is_never_agreed_to() {
        let programs = Programs::new();
        let path = programs.write("bin", "aws", "a");
        let binary = PluginBinary::found(path.clone()).expect("the program");
        programs.write("bin", "aws", "b");
        programs.write("bin", "aws", "a");
        assert_eq!(
            binary.look(Instant::now(), || Some(path.clone())),
            Look::Changed
        );
        assert!(!binary.verify(&path), "the contents agreed to are unknown");
    }

    #[test]
    fn consent_is_void_once_the_program_is_missing() {
        let programs = Programs::new();
        let found = definition(&config(&absolute_plugin(&programs)));
        let consent = settled(PluginConsent::seal(&found).expect("a seal"));
        std::fs::remove_file(&consent.binary.path).expect("removed");
        assert!(!consent.holds(&found));
        assert!(consent.is_void());
    }

    #[test]
    fn no_consent_is_given_for_a_program_that_is_not_there() {
        let programs = Programs::new();
        let missing = programs.dir("bin").join("aws");
        let found = definition(&config(&plugin(missing.to_str().expect("utf-8"))));
        assert!(PluginConsent::seal(&found).is_none());
        let empty = programs.dir("none").into_os_string();
        let searched = definition(&config(&plugin("aws")));
        assert!(PluginConsent::seal_under(&searched, Some(&empty)).is_none());
        assert!(PluginConsent::seal_under(&searched, None).is_none());
    }

    #[test]
    fn a_program_is_missing_only_when_its_search_is_known() {
        let programs = Programs::new();
        let missing = programs.dir("bin").join("aws");
        let named = definition(&config(&plugin(missing.to_str().expect("utf-8"))));
        assert_eq!(
            named.program_problem_under(None),
            Some(ProgramProblem::Missing)
        );
        let empty = programs.dir("none").into_os_string();
        let searched = definition(&config(&plugin("aws")));
        assert_eq!(
            searched.program_problem_under(Some(&empty)),
            Some(ProgramProblem::Missing)
        );
        // Without a `PATH`, `execvp` searches a default: nothing tells it is missing.
        assert_eq!(searched.program_problem_under(None), None);
        let mut kubeconfig = config(&plugin("aws"));
        let dropped = dropping(&mut kubeconfig, &["PATH"]);
        assert_eq!(dropped.program_problem_under(Some(&empty)), None);
        programs.write("bin", "aws", "a");
        let path = programs.dir("bin").into_os_string();
        assert_eq!(searched.program_problem_under(Some(&path)), None);
        assert_eq!(named.program_problem_under(None), None);
    }

    #[test]
    fn a_program_that_is_there_but_not_executable_is_told_from_a_missing_one() {
        use std::os::unix::fs::PermissionsExt as _;
        let programs = Programs::new();
        let file = programs.write("plain", "aws", "a");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644))
            .expect("not executable");
        let named = definition(&config(&plugin(file.to_str().expect("utf-8"))));
        assert_eq!(
            named.program_problem_under(None),
            Some(ProgramProblem::NotExecutable)
        );
        // Found on the `PATH` searched, after a directory without it.
        let search =
            std::env::join_paths([programs.dir("none"), programs.dir("plain")]).expect("a PATH");
        let searched = definition(&config(&plugin("aws")));
        assert_eq!(
            searched.program_problem_under(Some(&search)),
            Some(ProgramProblem::NotExecutable)
        );
        // Either way nothing resolves, so nothing is sealed or started.
        assert!(named.program.resolve(None).is_none());
        assert!(searched.program.resolve(Some(&search)).is_none());
        assert!(PluginConsent::seal_under(&searched, Some(&search)).is_none());

        // An executable one later on the `PATH` is the one `execvp` runs: no problem.
        let runs = programs.write("bin", "aws", "b");
        let later =
            std::env::join_paths([programs.dir("plain"), programs.dir("bin")]).expect("a PATH");
        assert_eq!(searched.program_problem_under(Some(&later)), None);
        assert_eq!(searched.program.resolve(Some(&later)), Some(runs));
    }

    /// What the app shows for a launch check's `refusal`.
    fn shown(refusal: String) -> String {
        crate::cluster::ClusterError::kube(kube::Error::Auth(kube::client::AuthError::AuthExec(
            refusal,
        )))
        .to_string()
    }

    /// The refusal the launch check gives for `definition`'s problem.
    fn refusal(definition: &PluginDefinition, problem: &ProgramProblem) -> String {
        let command = definition.program_command();
        match problem {
            ProgramProblem::Missing => crate::auth_plugin::PROGRAM_MISSING.to_owned(),
            ProgramProblem::NotExecutable => crate::auth_plugin::not_executable(command),
            ProgramProblem::Directory => crate::auth_plugin::directory(command),
        }
    }

    // A bare command found on a `PATH` directory with a space in it: the error names the
    // command, never the path the search found.
    #[test]
    fn a_bare_command_not_executable_on_a_spaced_path_dir_is_named_by_its_command_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let programs = Programs::new();
        let file = programs.write("Cloud Tools", "aws", "a");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644))
            .expect("not executable");
        let search = programs.dir("Cloud Tools").into_os_string();
        let searched = definition(&config(&plugin("aws")));
        let problem = searched.program_problem_under(Some(&search));
        assert_eq!(problem, Some(ProgramProblem::NotExecutable));
        let text = shown(refusal(&searched, &problem.expect("a problem")));
        assert!(
            text.contains("`aws`") && text.contains("not executable"),
            "{text}"
        );
        assert!(!text.contains("Cloud Tools"), "{text}");
        assert!(
            !text.contains(&*programs.0.path().to_string_lossy()),
            "{text}"
        );
        assert!(PluginConsent::seal_under(&searched, Some(&search)).is_none());
    }

    // A command with no file name names a directory: the error names nothing and shows no path.
    #[test]
    fn a_command_without_a_file_name_is_not_named() {
        let programs = Programs::new();
        let dir = programs.dir("tools");
        std::fs::create_dir_all(dir.join("bin")).expect("a dir");
        let search = dir.join("bin").into_os_string();
        let up = definition(&config(&plugin("..")));
        let problem = up.program_problem_under(Some(&search));
        assert_eq!(problem, Some(ProgramProblem::Directory));
        for problem in [ProgramProblem::NotExecutable, ProgramProblem::Directory] {
            let text = shown(refusal(&up, &problem));
            assert!(text.contains("the exec auth plugin's"), "{text}");
            assert!(!text.contains('`') && !text.contains(".."), "{text}");
            assert!(!text.contains('/'), "{text}");
        }
        let named = format!("{}/..", dir.join("bin").display());
        let parent = definition(&config(&plugin(&named)));
        let problem = parent.program_problem_under(None);
        assert_eq!(problem, Some(ProgramProblem::Directory));
        let text = shown(refusal(&parent, &problem.expect("a problem")));
        assert!(!text.contains('`') && !text.contains('/'), "{text}");
    }

    // A named path that is not executable is named by its file name only.
    #[test]
    fn a_named_path_not_executable_is_named_by_its_file_name_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let programs = Programs::new();
        let file = programs.write("bin", "kubelogin", "a");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644))
            .expect("not executable");
        let named = definition(&config(&plugin(file.to_str().expect("utf-8"))));
        let problem = named.program_problem_under(None);
        assert_eq!(problem, Some(ProgramProblem::NotExecutable));
        let text = shown(refusal(&named, &problem.expect("a problem")));
        assert!(text.contains("`kubelogin`"), "{text}");
        assert!(!text.contains('/'), "{text}");
    }

    // A directory where the program should be is refused as a directory, not as a file to make
    // executable, and nothing is sealed or started.
    #[test]
    fn a_directory_for_a_program_is_refused_as_a_directory() {
        use std::os::unix::fs::PermissionsExt as _;
        let programs = Programs::new();
        let at = programs.dir("tools").join("aws");
        std::fs::create_dir_all(&at).expect("a dir");
        let named = definition(&config(&plugin(at.to_str().expect("utf-8"))));
        let problem = named.program_problem_under(None);
        assert_eq!(problem, Some(ProgramProblem::Directory));
        assert!(named.program.resolve(None).is_none());
        assert!(PluginConsent::seal_under(&named, None).is_none());
        let text = shown(refusal(&named, &problem.expect("a problem")));
        assert!(
            text.contains("`aws`") && text.contains("is a directory"),
            "{text}"
        );
        assert!(!text.contains("chmod"), "{text}");
        assert!(!text.contains("tools"), "{text}");

        // The only match on the `PATH` searched is a directory.
        let search = programs.dir("tools").into_os_string();
        let searched = definition(&config(&plugin("aws")));
        assert_eq!(
            searched.program_problem_under(Some(&search)),
            Some(ProgramProblem::Directory)
        );
        assert!(PluginConsent::seal_under(&searched, Some(&search)).is_none());

        // A file that is there but not executable, later on the `PATH`: that is what to fix.
        let file = programs.write("plain", "aws", "a");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644))
            .expect("not executable");
        let both =
            std::env::join_paths([programs.dir("tools"), programs.dir("plain")]).expect("a PATH");
        assert_eq!(
            searched.program_problem_under(Some(&both)),
            Some(ProgramProblem::NotExecutable)
        );
    }

    /// A consent given over `definition`, saved as its keep-watching entry would save it.
    fn saved_over(definition: &PluginDefinition) -> SavedSignIn {
        let consent = settled(PluginConsent::seal(definition).expect("a seal"));
        consent.saved().expect("a consent in force saves")
    }

    #[test]
    fn a_saved_consent_reads_back_over_the_same_definition_and_program() {
        let programs = Programs::new();
        let found = definition(&config(&absolute_plugin(&programs)));
        let saved = saved_over(&found);
        assert_eq!(
            saved.program,
            programs.dir("bin").join("aws").to_str().unwrap()
        );
        assert_eq!(saved.sha256.len(), 64);
        assert_eq!(format!("{saved:?}"), "SavedSignIn { .. }");
        let text = toml::to_string(&saved).expect("typed fields");
        assert_eq!(
            toml::from_str::<SavedSignIn>(&text).expect("read back"),
            saved
        );

        let restored = PluginConsent::restore(&found, &saved).expect("it holds");
        assert!(restored.holds(&found));
        assert!(restored.verify(&found));
        assert_eq!(
            restored.saved().as_ref(),
            Some(&saved),
            "saved the same again"
        );
    }

    #[test]
    fn a_saved_consent_is_void_on_a_definition_change() {
        let programs = Programs::new();
        let user = absolute_plugin(&programs);
        let saved = saved_over(&definition(&config(&user)));
        let original = text(&user);
        for (from, to) in [
            ("get-token", "get-other"),
            ("value: prod", "value: staging"),
            ("https://a.example", "https://b.example"),
            ("user: u\n", "user: u\n    namespace: other\n"),
        ] {
            let edited = Kubeconfig::from_yaml(&original.replace(from, to)).expect("a kubeconfig");
            assert!(
                PluginConsent::restore(&definition(&edited), &saved).is_none(),
                "{from} -> {to}"
            );
        }
    }

    #[test]
    fn a_saved_consent_is_void_once_its_program_changes_or_moves() {
        let programs = Programs::new();
        let found = definition(&config(&absolute_plugin(&programs)));
        let saved = saved_over(&found);

        // Another program at the same path: a CLI upgrade.
        programs.write("bin", "aws", "b");
        assert!(
            PluginConsent::restore(&found, &saved).is_none(),
            "new contents"
        );
        // The same contents again are the program agreed to.
        programs.write("bin", "aws", "a");
        assert!(PluginConsent::restore(&found, &saved).is_some());
        std::fs::remove_file(programs.dir("bin").join("aws")).expect("removed");
        assert!(PluginConsent::restore(&found, &saved).is_none(), "missing");

        // Found on `PATH`: another directory first is another program, the same contents too.
        programs.write("first", "aws", "a");
        programs.write("second", "aws", "a");
        let on_path = definition(&config(&plugin("aws")));
        let first = programs.dir("first").into_os_string();
        let consent = settled(PluginConsent::seal_under(&on_path, Some(&first)).expect("a seal"));
        let saved = consent.saved().expect("saved");
        assert!(PluginConsent::restore_under(&on_path, &saved, Some(&first)).is_some());
        let second =
            std::env::join_paths([programs.dir("second"), programs.dir("first")]).expect("a PATH");
        assert!(PluginConsent::restore_under(&on_path, &saved, Some(&second)).is_none());
    }

    #[test]
    fn a_tampered_saved_consent_never_holds() {
        let programs = Programs::new();
        let found = definition(&config(&absolute_plugin(&programs)));
        let saved = saved_over(&found);
        let tampered = |edit: &dyn Fn(&mut SavedSignIn)| {
            let mut copy = saved.clone();
            edit(&mut copy);
            PluginConsent::restore(&found, &copy).is_none()
        };
        assert!(tampered(&|s| s.seal = "00".repeat(32)));
        assert!(tampered(&|s| s.salt = "11".repeat(SALT_BYTES)));
        assert!(tampered(&|s| s.sha256 = "00".repeat(32)));
        assert!(tampered(&|s| s.seal = s.seal.to_uppercase()));
        assert!(tampered(&|s| s.salt.push('0')));
        assert!(tampered(&|s| s.program = "/usr/bin/true".to_owned()));
    }

    #[test]
    fn a_void_consent_saves_nothing() {
        let programs = Programs::new();
        let found = definition(&config(&absolute_plugin(&programs)));
        let consent = settled(PluginConsent::seal(&found).expect("a seal"));
        consent.void();
        assert!(consent.saved().is_none());
        let changed = settled(PluginConsent::seal(&found).expect("a seal"));
        programs.write("bin", "aws", "longer contents");
        assert!(changed.saved().is_none(), "its program changed");
        assert!(changed.is_void());
    }

    #[test]
    fn an_entry_reads_with_or_without_a_saved_sign_in() {
        let plain: WatchedCluster =
            toml::from_str("context = \"dev\"\nserver = \"https://a.example\"\n")
                .expect("an entry");
        assert_eq!(plain, WatchedCluster::new("dev", "https://a.example"));
        let mut entry = plain.clone();
        entry.sign_in = Some(SavedSignIn {
            salt: "00".repeat(SALT_BYTES),
            seal: "00".repeat(32),
            program: "/usr/local/bin/aws".to_owned(),
            sha256: "00".repeat(32),
        });
        let text = toml::to_string(&entry).expect("toml");
        assert!(text.contains("sha256 = "), "{text}");
        assert_eq!(
            toml::from_str::<WatchedCluster>(&text).expect("read back"),
            entry
        );
        assert!(entry.same_route(&plain));
    }
}
