//! A folder in the settings' `kubeconfig_paths`: one kubeconfig file per cluster, read in name
//! order as if each file had been listed there itself.
//!
//! The list of configured paths stays what identifies a read. A folder is listed again at every
//! read, so a file that appears, goes or changes is judged by the rules for a listed file
//! ([`crate::recheck::ContextHistory`]). Two things a listed file never needs are added:
//!
//! - A folder that can't be listed fails with everything it may hold ([`Ranks`]).
//! - A file that shows no sign of being a kubeconfig is skipped, not failed, so a stray note does
//!   not hold the clusters after it. One that gave something when it last loaded still fails, and
//!   so does a folder that is gone ([`fail_lost`]).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use super::{InputFile, LoadedKubeconfig, decode_config, open_nonblocking};

/// The most entries a folder may hold, not counting those [`left_out`] by name.
pub const MAX_ENTRIES: usize = 500;
/// The largest file read from a folder.
pub const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
/// The most bytes read from one folder.
pub const MAX_FOLDER_BYTES: u64 = 32 * 1024 * 1024;

thread_local! {
    /// The files this thread reads only up to [`MAX_FILE_BYTES`] now. A loader takes a plain list
    /// of paths, so what is a folder's file reaches the step that reads it this way.
    static LIMITED: RefCell<HashSet<PathBuf>> = RefCell::default();
}

/// Runs `read`, which reads each of `files` only up to the limit.
fn with_limited<T>(files: &HashSet<PathBuf>, read: impl FnOnce() -> T) -> T {
    LIMITED.with(|limited| limited.borrow_mut().clone_from(files));
    let result = read();
    LIMITED.with(|limited| limited.borrow_mut().clear());
    result
}

/// How many bytes of the file at `path` may be read now: a file listed by itself has no limit.
pub(super) fn limit_of(path: &Path) -> u64 {
    LIMITED.with(|limited| {
        if limited.borrow().contains(path) {
            MAX_FILE_BYTES
        } else {
            u64::MAX
        }
    })
}

/// Why a file over the limit is not read.
pub(super) fn too_large() -> String {
    format!(
        "the file is larger than {} MiB",
        MAX_FILE_BYTES / 1024 / 1024
    )
}

/// A file in a configured folder that gave nothing and holds nothing back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedFile {
    pub path: PathBuf,
    pub reason: SkipReason,
}

/// Why a file in a folder was skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// It was read, and it is something else.
    OtherContent,
    /// It does not parse, and nothing in it looks like a kubeconfig.
    Unparsed,
    /// A subfolder, a pipe or a device.
    NotAFile,
}

/// Whether a folder's entry is left out by its name: a hidden file, what an editor or `kubectl`
/// leaves beside a file, or a Markdown note.
pub(crate) fn left_out(name: &OsStr) -> bool {
    const ENDINGS: [&str; 11] = [
        ".swp",
        ".swo",
        ".swx",
        ".tmp",
        ".bak",
        ".orig",
        ".rej",
        ".lock",
        ".md",
        ".markdown",
        "~",
    ];
    let name = name.to_string_lossy().to_ascii_lowercase();
    name.starts_with('.')
        || (name.starts_with('#') && name.ends_with('#'))
        || ENDINGS.iter().any(|ending| name.ends_with(ending))
}

/// The names in `folder` that are not [`left_out`], in byte order. Fails past [`MAX_ENTRIES`].
fn names(folder: &Path) -> Result<Vec<OsString>, String> {
    let unread = |e: std::io::Error| format!("could not read the folder: {e}");
    let mut names = Vec::new();
    for entry in std::fs::read_dir(folder).map_err(unread)? {
        let name = entry.map_err(unread)?.file_name();
        if left_out(&name) {
            continue;
        }
        if names.len() == MAX_ENTRIES {
            return Err(format!(
                "the folder holds more than {MAX_ENTRIES} files, so none of them is read"
            ));
        }
        names.push(name);
    }
    names.sort();
    Ok(names)
}

/// The symbolic links in `folder`, whose targets have to be watched where they are.
pub(crate) fn links(folder: &Path) -> Vec<PathBuf> {
    names(folder)
        .unwrap_or_default()
        .into_iter()
        .map(|name| folder.join(name))
        .filter(|path| {
            std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink())
        })
        .collect()
}

/// What a folder held when it was listed.
#[derive(Default)]
struct Found {
    files: Vec<PathBuf>,
    too_large: Vec<PathBuf>,
    not_files: Vec<PathBuf>,
}

impl Found {
    fn of(folder: &Path) -> Result<Self, String> {
        let mut found = Found::default();
        let mut total = 0;
        for path in names(folder)?.into_iter().map(|name| folder.join(name)) {
            // Links are followed, as for a listed file.
            match std::fs::metadata(&path) {
                Ok(meta) if !meta.is_file() => {
                    found.not_files.push(path);
                    continue;
                }
                Ok(meta) if meta.len() > MAX_FILE_BYTES => found.too_large.push(path.clone()),
                Ok(meta) => total += meta.len(),
                // Gone since the folder was listed. A link without its target is still an entry.
                Err(e)
                    if e.kind() == std::io::ErrorKind::NotFound
                        && std::fs::symlink_metadata(&path).is_err() =>
                {
                    continue;
                }
                // Reading it says why it can't be read.
                Err(_) => {}
            }
            found.files.push(path);
        }
        if total > MAX_FOLDER_BYTES {
            return Err(format!(
                "the files in the folder are larger than {} MiB together, so none of them is read",
                MAX_FOLDER_BYTES / 1024 / 1024
            ));
        }
        Ok(found)
    }
}

/// The configured paths with each folder followed by its files, as the disk has them now.
pub(super) struct Listing {
    /// Every path in the order it ranks.
    pub paths: Vec<PathBuf>,
    /// The folders that could be listed.
    folders: Vec<PathBuf>,
    /// The paths that come from a folder.
    members: HashSet<PathBuf>,
    /// Folders, and files in them, that are not read, with why.
    failed: Vec<(PathBuf, String)>,
    not_files: Vec<PathBuf>,
}

impl Listing {
    /// Lists `paths`. Those in `files_only` (from `KUBECONFIG`, say) are never read as a folder.
    /// A file listed by itself keeps its own place.
    pub fn of(paths: &[PathBuf], files_only: &[PathBuf]) -> Self {
        let mut listing = Listing {
            paths: Vec::new(),
            folders: Vec::new(),
            members: HashSet::new(),
            failed: Vec::new(),
            not_files: Vec::new(),
        };
        for path in paths {
            listing.paths.push(path.clone());
            if files_only.contains(path) || !path.is_dir() {
                continue;
            }
            let found = match Found::of(path) {
                Ok(found) => found,
                Err(why) => {
                    listing.failed.push((path.clone(), why));
                    continue;
                }
            };
            listing.folders.push(path.clone());
            for file in found.files {
                if !paths.contains(&file) && listing.members.insert(file.clone()) {
                    listing.paths.push(file);
                }
            }
            let too_large = found
                .too_large
                .into_iter()
                .filter(|p| !paths.contains(p))
                .map(|path| (path, too_large()));
            listing.failed.extend(too_large);
            let not_files = found.not_files.into_iter();
            listing
                .not_files
                .extend(not_files.filter(|p| !paths.contains(p)));
        }
        listing
    }

    fn has_folder(&self) -> bool {
        !self.folders.is_empty() || !self.failed.is_empty()
    }

    /// Whether `path` was not read here, for a reason of the folder's own.
    fn unread(&self, path: &Path) -> bool {
        self.failed.iter().any(|(failed, _)| failed == path)
    }

    /// The files to read, in order.
    pub fn files(&self) -> Vec<PathBuf> {
        self.paths
            .iter()
            .filter(|path| !self.folders.contains(path) && !self.unread(path))
            .cloned()
            .collect()
    }

    /// Each of [`Self::paths`] as it stands, to tell whether it changed during a read.
    pub fn inputs(&self) -> Vec<InputFile> {
        self.paths
            .iter()
            .map(|path| {
                if self.folders.contains(path) {
                    // Its files are inputs of their own. Its own times say nothing: any hidden
                    // file written in it moves them.
                    InputFile::Folder { listed: true }
                } else if self.unread(path) {
                    InputFile::unread(path)
                } else if self.members.contains(path) {
                    InputFile::up_to(path, MAX_FILE_BYTES)
                } else {
                    InputFile::of(path)
                }
            })
            .collect()
    }

    /// The paths to tell a front end about, and whether each exists: a file a folder holds goes
    /// without saying, unless it is a link without its target.
    pub fn exist(&self) -> Vec<(PathBuf, bool)> {
        self.paths
            .iter()
            .map(|path| (path.clone(), path.exists()))
            .filter(|(path, exists)| !exists || !self.members.contains(path))
            .collect()
    }

    /// Loads the files with `load`, and puts in what the folders add to the result.
    pub fn load(&self, load: fn(&[PathBuf]) -> LoadedKubeconfig) -> LoadedKubeconfig {
        if !self.has_folder() {
            return load(&self.paths);
        }
        let mut loaded = with_limited(&self.members, || load(&self.files()));
        loaded.paths.clone_from(&self.paths);
        loaded.folders.clone_from(&self.folders);
        self.skip_other_files(&mut loaded);
        loaded.errors.extend(self.failed.iter().cloned());
        loaded
    }

    /// Takes the files that are no kubeconfig out of the failed ones, and names those that loaded
    /// as something else.
    fn skip_other_files(&self, loaded: &mut LoadedKubeconfig) {
        let mut skipped = Vec::new();
        loaded.errors.retain(|(path, _)| {
            let skip = self.members.contains(path) && is_something_else(path);
            if skip {
                skipped.push(SkippedFile {
                    path: path.clone(),
                    reason: SkipReason::Unparsed,
                });
            }
            !skip
        });
        for (path, _) in &loaded.defines {
            if self.members.contains(path)
                && !loaded.gives(path)
                && !loaded.blank.contains(path)
                && is_something_else(path)
            {
                skipped.push(SkippedFile {
                    path: path.clone(),
                    reason: SkipReason::OtherContent,
                });
            }
        }
        skipped.extend(self.not_files.iter().map(|path| SkippedFile {
            path: path.clone(),
            reason: SkipReason::NotAFile,
        }));
        loaded.skipped = skipped;
    }
}

/// Whether the file at `path` can be read and shows no sign of being a kubeconfig.
fn is_something_else(path: &Path) -> bool {
    use std::io::Read;
    let read = || -> std::io::Result<Option<Vec<u8>>> {
        if !std::fs::metadata(path)?.is_file() {
            return Ok(None);
        }
        let mut bytes = Vec::new();
        let file = open_nonblocking(path)?;
        file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
        Ok(Some(bytes).filter(|bytes| bytes.len() as u64 <= MAX_FILE_BYTES))
    };
    matches!(read(), Ok(Some(bytes)) if !may_be_kubeconfig(&bytes))
}

/// Whether `bytes` may be a kubeconfig, or one cut short or damaged: a line has one of its keys,
/// or the text ends where one may begin. In doubt it may be: what it defines is then unknown,
/// which only holds clusters back.
fn may_be_kubeconfig(bytes: &[u8]) -> bool {
    let utf16 = bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]);
    let text = if utf16 {
        match decode_config(bytes.to_vec()) {
            Ok(text) => text,
            Err(_) => return true,
        }
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    };
    ends_in_a_key(&text) || text.lines().any(has_kubeconfig_key)
}

/// Whether `line` has `clusters:`, `contexts:`, `users:`, `current-context:` or `kind: Config`,
/// quoted or not, and is no comment.
fn has_kubeconfig_key(line: &str) -> bool {
    const KEYS: [&str; 5] = ["clusters", "contexts", "users", "current-context", "kind"];
    if line.trim_start().starts_with('#') {
        return false;
    }
    KEYS.iter().any(|key| {
        line.match_indices(key).any(|(at, _)| {
            let starts = line[..at]
                .chars()
                .next_back()
                .is_none_or(|c| c.is_whitespace() || "\"'{,-\u{feff}".contains(c));
            let after = line[at + key.len()..].trim_start_matches(['"', '\'']);
            let Some(value) = after.trim_start().strip_prefix(':') else {
                return false;
            };
            starts && (*key != "kind" || is_config(value))
        })
    })
}

/// Whether the value after `kind:` is `Config`, and not `ConfigMap`.
fn is_config(value: &str) -> bool {
    value
        .trim_start()
        .trim_start_matches(['"', '\''])
        .strip_prefix("Config")
        .is_some_and(|rest| !rest.starts_with(|c: char| c.is_ascii_alphanumeric()))
}

/// Whether `text` stops inside what may be a kubeconfig's key, or inside a JSON object.
fn ends_in_a_key(text: &str) -> bool {
    const KEYS: [&str; 8] = [
        "apiVersion",
        "clusters",
        "contexts",
        "current-context",
        "extensions",
        "kind",
        "preferences",
        "users",
    ];
    let json = text.trim_start_matches('\u{feff}').trim();
    if json.starts_with('{') && !json.ends_with('}') {
        return true;
    }
    let last = text.rsplit('\n').next().unwrap_or_default().trim();
    let word = last.trim_start_matches(['"', '\'']);
    !last.is_empty() && KEYS.iter().any(|key| key.starts_with(word))
}

/// Counts as failed what a folder no longer shows, of the files in `known`, which gave something
/// when they last loaded: a file that turned into something else, and a folder that is gone. A
/// file gone from a folder that could be listed is gone, as a listed file is.
pub(crate) fn fail_lost(loaded: &mut LoadedKubeconfig, known: &HashSet<PathBuf>) {
    let mut lost: Vec<(PathBuf, String)> = Vec::new();
    loaded.skipped.retain(|file| {
        let why = match file.reason {
            // Read and understood, so it is known to define nothing now.
            SkipReason::OtherContent => return true,
            SkipReason::Unparsed => "the file is no kubeconfig any more",
            SkipReason::NotAFile => "not a regular file",
        };
        let held = known.contains(&file.path);
        if held {
            lost.push((file.path.clone(), why.to_owned()));
        }
        !held
    });
    let shown: HashSet<&PathBuf> = loaded.paths.iter().collect();
    for path in known.iter().filter(|path| !shown.contains(path)) {
        let Some(folder) = path.parent() else {
            continue;
        };
        let is = |other: &PathBuf| other.as_path() == folder;
        if loaded.paths.iter().any(is)
            && !loaded.folders.iter().any(is)
            && !loaded.defines.iter().any(|(path, _)| is(path))
            && !loaded.errors.iter().chain(&lost).any(|(path, _)| is(path))
        {
            lost.push((
                folder.to_path_buf(),
                "the folder is gone; its clusters stay until it is back or its path is removed \
                 in Settings"
                    .to_owned(),
            ));
        }
    }
    loaded.errors.extend(lost);
}

/// Where each path of a load ranks, and which failed.
pub(crate) struct Ranks<'a> {
    paths: &'a [PathBuf],
    at: HashMap<&'a Path, usize>,
    failed: HashSet<&'a Path>,
    first_failed: Option<usize>,
}

impl<'a> Ranks<'a> {
    pub fn of(loaded: &'a LoadedKubeconfig) -> Self {
        let mut at = HashMap::new();
        for (index, path) in loaded.paths.iter().enumerate() {
            at.entry(path.as_path()).or_insert(index);
        }
        let failed: HashSet<&Path> = loaded.errors.iter().map(|(p, _)| p.as_path()).collect();
        let mut ranks = Ranks {
            paths: &loaded.paths,
            at,
            failed,
            first_failed: None,
        };
        ranks.first_failed = ranks.failed.iter().filter_map(|p| ranks.rank(p)).min();
        ranks
    }

    /// Where `path` ranks. A file its folder does not show ranks where it would be in it; a path
    /// that is neither listed nor in a listed folder ranks nowhere.
    fn rank(&self, path: &Path) -> Option<usize> {
        // Odd for a path of the load, even for a place between two.
        if let Some(at) = self.at.get(path) {
            return Some(2 * at + 1);
        }
        let folder = path.parent()?;
        let first = self.at.get(folder)? + 1;
        let before = self.paths[first..]
            .iter()
            .take_while(|p| p.parent() == Some(folder) && p.as_path() < path)
            .count();
        Some(2 * (first + before))
    }

    /// Whether a failed file ranks above `path` (or is `path`, with `or_at`), so it could define
    /// what `path` does.
    pub fn masked(&self, path: &Path, or_at: bool) -> bool {
        match (self.first_failed, self.rank(path)) {
            (Some(failed), Some(at)) => failed < at || (or_at && failed == at),
            _ => false,
        }
    }

    /// Whether what `path` defines is unknown: it failed, or its folder did and the load does not
    /// show it.
    pub fn unknown(&self, path: &Path) -> bool {
        self.failed.contains(path)
            || (!self.at.contains_key(path)
                && path.parent().is_some_and(|dir| self.failed.contains(dir)))
    }
}

#[cfg(test)]
#[path = "folder_tests.rs"]
mod tests;
