//! Named cluster sets (ADR-0014): the typed `cluster_sets` setting in `settings.toml`.
//!
//! A set has a name and 2 to 32 members, each pinned to a context and its API server as a
//! [`ClusterPin`]. A context that now points elsewhere is reported as changed, never treated as
//! the same cluster. An entry this version cannot use is left out when loading and stays in the
//! file. Every change goes through the settings save path and its cross-process lock.

use std::collections::BTreeSet;
use std::hash::{BuildHasher, RandomState};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::display::{MAX_CUSTOM_NAME_CHARS, clean_custom_name, cluster_name_key};
use crate::settings::{ClusterPin, Settings, SettingsError, edit_settings_locked, load_settings};

/// The key of the setting in `settings.toml`.
pub(crate) const SECTION_KEY: &str = "cluster_sets";
/// The fewest clusters a set combines.
pub const MIN_CLUSTER_SET_MEMBERS: usize = 2;
/// A saved set can name as many clusters as Flint can keep watching.
pub const MAX_CLUSTER_SET_MEMBERS: usize = crate::keep_watching::MAX_WATCHED_CLUSTERS;
/// The most clusters Open Together or one fleet run can take.
pub const MAX_OPEN_TOGETHER_MEMBERS: usize = 5;

/// Why the picker or a settings change cannot add another member.
pub fn too_many_members() -> String {
    format!("a cluster set holds at most {MAX_CLUSTER_SET_MEMBERS} clusters")
}

/// A saved selection of clusters. Build one with [`ClusterSet::new`], which enforces the limits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterSet {
    /// Stays the same through renames, so a change aimed at this set can't reach another that
    /// took its name.
    pub id: String,
    pub name: String,
    pub members: Vec<ClusterPin>,
}

/// Where a member stands against the current kubeconfig.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberStatus {
    /// Its context still points at the pinned server.
    Current,
    /// Its context now points at another server, so it is not the cluster that was chosen.
    Changed,
    /// Its context is gone, or has no server.
    Missing,
}

impl ClusterSet {
    /// A set of `members` under `name` (trimmed), or why it cannot be one. The reason never
    /// quotes a server, which may hold credentials.
    pub fn new(name: &str, members: Vec<ClusterPin>) -> Result<Self, String> {
        let name = checked_name(name, &members)?;
        Ok(Self {
            id: new_set_id(),
            name,
            members,
        })
    }

    /// Each member with its status, in order. `current_server` gives the server a context points
    /// at now, or `None` when the context is gone or has no server. A blank server is no server.
    pub fn member_statuses<'s>(
        &self,
        current_server: impl Fn(&str) -> Option<&'s str>,
    ) -> Vec<(&ClusterPin, MemberStatus)> {
        self.members
            .iter()
            .map(|pin| {
                let server = current_server(&pin.context).filter(|s| !s.trim().is_empty());
                let status = match server {
                    Some(server) if pin.matches(&pin.context, server) => MemberStatus::Current,
                    Some(_) => MemberStatus::Changed,
                    None => MemberStatus::Missing,
                };
                (pin, status)
            })
            .collect()
    }

    /// The form in which two set names count as the same name.
    fn key(&self) -> String {
        cluster_name_key(&self.name)
    }
}

/// `name` cleaned, if it and `members` can make a set, or why not.
fn checked_name(name: &str, members: &[ClusterPin]) -> Result<String, String> {
    let name = clean_custom_name(name).ok_or_else(|| {
        format!(
            "a cluster set name has 1 to {MAX_CUSTOM_NAME_CHARS} letters, digits or any of {}",
            crate::display::CUSTOM_NAME_PUNCTUATION
        )
    })?;
    if members.len() > MAX_CLUSTER_SET_MEMBERS {
        return Err(too_many_members());
    }
    if members.len() < MIN_CLUSTER_SET_MEMBERS {
        return Err(format!(
            "a cluster set needs at least {MIN_CLUSTER_SET_MEMBERS} clusters"
        ));
    }
    if members
        .iter()
        .any(|m| m.context.trim().is_empty() || m.server.trim().is_empty())
    {
        return Err("each cluster in a set needs a context and a server".to_owned());
    }
    // A context points at one server, so a second pin for it could never be current.
    let contexts: BTreeSet<&str> = members.iter().map(|m| m.context.as_str()).collect();
    if contexts.len() != members.len() {
        return Err("a cluster set lists each context once".to_owned());
    }
    Ok(name)
}

/// A new set id: 128 bits from the standard library's per-instance random keys.
fn new_set_id() -> String {
    let half = || RandomState::new().hash_one(0u8);
    format!("{:016x}{:016x}", half(), half())
}

/// The saved sets in `settings.toml`, without the entries this version cannot use.
pub fn load_cluster_sets(dir: &Path) -> Result<Vec<ClusterSet>, SettingsError> {
    load_settings(dir).map(|settings| settings.cluster_sets)
}

/// Saves a new set. A name another set already goes by is an error. Returns the settings as
/// written.
pub fn create_cluster_set(
    dir: &Path,
    name: &str,
    members: &[ClusterPin],
) -> Result<Settings, SettingsError> {
    edit_entries(dir, |entries, path| {
        let set = ClusterSet::new(name, members.to_vec()).map_err(|r| invalid(path, r))?;
        if name_held(entries, &set.key(), None) {
            return Err(name_taken(path, &set.name));
        }
        entries.push(toml::Value::try_from(&set)?);
        Ok(true)
    })
}

/// Renames the set with this `id`. It may change the case of its own name, but not take a name
/// any other entry holds, shown or not. Every other entry stays. Returns the settings as written.
pub fn rename_cluster_set(dir: &Path, id: &str, new_name: &str) -> Result<Settings, SettingsError> {
    edit_entries(dir, |entries, path| {
        let cleaned = clean_custom_name(new_name).ok_or_else(|| {
            invalid(
                path,
                format!("a cluster set name has 1 to {MAX_CUSTOM_NAME_CHARS} allowed characters"),
            )
        })?;
        let (index, set) = shown_entries(entries)
            .into_iter()
            .find(|(_, set)| set.id == id)
            .ok_or_else(|| invalid(path, "that cluster set no longer exists".to_owned()))?;
        let new_key = cluster_name_key(&cleaned);
        if new_key != set.key() && name_held(entries, &new_key, Some(index)) {
            return Err(name_taken(path, &cleaned));
        }
        let table = entries[index].as_table_mut().expect("a readable entry");
        table.insert("name".into(), toml::Value::String(cleaned));
        Ok(true)
    })
}

/// Replaces the members of the set with this `id`, which must still be `expected`: an edit made
/// against members that changed meanwhile is refused. The limits of [`ClusterSet::new`] hold.
/// A member kept as it was keeps its entry as written. Members already as asked write nothing.
/// Returns the settings as written.
pub fn set_cluster_set_members(
    dir: &Path,
    id: &str,
    expected: &[ClusterPin],
    members: &[ClusterPin],
) -> Result<Settings, SettingsError> {
    edit_entries(dir, |entries, path| {
        let (index, set) = shown_entries(entries)
            .into_iter()
            .find(|(_, set)| set.id == id)
            .ok_or_else(|| invalid(path, "that cluster set no longer exists".to_owned()))?;
        if set.members == members {
            return Ok(false);
        }
        if set.members != expected {
            return Err(invalid(
                path,
                "that cluster set's members changed since editing began".to_owned(),
            ));
        }
        checked_name(&set.name, members).map_err(|r| invalid(path, r))?;
        let table = entries[index].as_table_mut().expect("a readable entry");
        let written = match table.get("members") {
            Some(toml::Value::Array(written)) => written.clone(),
            _ => Vec::new(),
        };
        let mut next = Vec::with_capacity(members.len());
        for member in members {
            let kept = set
                .members
                .iter()
                .position(|old| old == member)
                .and_then(|at| written.get(at));
            next.push(match kept {
                Some(entry) => entry.clone(),
                None => toml::Value::try_from(member)?,
            });
        }
        table.insert("members".into(), toml::Value::Array(next));
        Ok(true)
    })
}

/// Deletes the set with this `id`, and only that entry: another that shares its name is a
/// distinct set and takes its place. Deleting a set that is not there writes nothing. Returns the
/// settings as written.
pub fn delete_cluster_set(dir: &Path, id: &str) -> Result<Settings, SettingsError> {
    edit_entries(dir, |entries, _| {
        let found = shown_entries(entries)
            .into_iter()
            .find(|(_, set)| set.id == id);
        let Some((index, _)) = found else {
            return Ok(false);
        };
        entries.remove(index);
        Ok(true)
    })
}

/// Edits the raw entries under the save lock, so entries this version cannot read survive. The
/// file is written only when `edit` returns `true`. A `cluster_sets` that is not a list is an
/// error and leaves the file as it is.
fn edit_entries(
    dir: &Path,
    edit: impl FnOnce(&mut Vec<toml::Value>, &Path) -> Result<bool, SettingsError>,
) -> Result<Settings, SettingsError> {
    edit_settings_locked(dir, |table, path| {
        let mut entries = match table.remove(SECTION_KEY) {
            Some(toml::Value::Array(entries)) => entries,
            None => Vec::new(),
            Some(_) => {
                return Err(invalid(path, format!("{SECTION_KEY} is not a list")));
            }
        };
        let changed = edit(&mut entries, path)?;
        if !entries.is_empty() {
            table.insert(SECTION_KEY.into(), toml::Value::Array(entries));
        }
        Ok(changed)
    })
}

/// Whether a readable entry other than the one at `except` goes by `key`.
fn name_held(entries: &[toml::Value], key: &str, except: Option<usize>) -> bool {
    entries.iter().enumerate().any(|(at, entry)| {
        Some(at) != except && readable(entry).is_some_and(|set| set.key() == key)
    })
}

/// `entry` as a set, if it is a valid one.
fn readable(entry: &toml::Value) -> Option<ClusterSet> {
    let set: ClusterSet = entry.clone().try_into().ok()?;
    if set.id.trim().is_empty() {
        return None;
    }
    let name = checked_name(&set.name, &set.members).ok()?;
    Some(ClusterSet { name, ..set })
}

/// The entries loading shows, with their indexes: valid ones, the first of any that share a name
/// or an id.
fn shown_entries(entries: &[toml::Value]) -> Vec<(usize, ClusterSet)> {
    let (mut names, mut ids) = (BTreeSet::new(), BTreeSet::new());
    entries
        .iter()
        .enumerate()
        .filter_map(|(at, entry)| Some((at, readable(entry)?)))
        .filter(|(_, set)| {
            let shown = !names.contains(&set.key()) && !ids.contains(&set.id);
            if shown {
                names.insert(set.key());
                ids.insert(set.id.clone());
            }
            shown
        })
        .collect()
}

/// The sets `value` holds, as loading shows them.
fn visible_sets(value: &toml::Value) -> Vec<ClusterSet> {
    let Some(entries) = value.as_array() else {
        return Vec::new();
    };
    shown_entries(entries)
        .into_iter()
        .map(|(_, set)| set)
        .collect()
}

/// How many entries of `value` loading leaves out, counting a value that is not a list as one.
pub(crate) fn ignored_entries(value: &toml::Value) -> usize {
    value
        .as_array()
        .map_or(1, |entries| entries.len() - visible_sets(value).len())
}

/// Reads `cluster_sets` so that a bad entry costs only that entry, never the settings file.
pub(crate) fn readable_cluster_sets<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<ClusterSet>, D::Error> {
    Ok(visible_sets(&toml::Value::deserialize(deserializer)?))
}

fn invalid(path: &Path, reason: String) -> SettingsError {
    SettingsError::Invalid {
        path: path.to_owned(),
        reason,
    }
}

fn name_taken(path: &Path, name: &str) -> SettingsError {
    invalid(
        path,
        format!("another cluster set already goes by {name:?}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{SETTINGS_FILE, set_trusted};

    fn pins(count: usize) -> Vec<ClusterPin> {
        (0..count)
            .map(|i| ClusterPin::new(format!("ctx-{i}"), format!("https://{i}.example:6443")))
            .collect()
    }

    fn names(settings: &Settings) -> Vec<&str> {
        settings
            .cluster_sets
            .iter()
            .map(|set| set.name.as_str())
            .collect()
    }

    fn reason(error: SettingsError) -> String {
        match error {
            SettingsError::Invalid { reason, .. } => reason,
            other => panic!("expected an invalid setting, got {other}"),
        }
    }

    fn write(dir: &Path, text: &str) {
        std::fs::write(dir.join(SETTINGS_FILE), text).unwrap();
    }

    fn read(dir: &Path) -> String {
        std::fs::read_to_string(dir.join(SETTINGS_FILE)).unwrap()
    }

    #[test]
    fn a_set_round_trips_through_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let written = create_cluster_set(dir.path(), "  prod regions ", &pins(12)).unwrap();
        let loaded = load_cluster_sets(dir.path()).unwrap();
        assert_eq!(loaded, written.cluster_sets);
        assert_eq!(loaded[0].name, "prod regions");
        assert_eq!(loaded[0].members, pins(12));
        assert!(read(dir.path()).contains("[[cluster_sets.members]]"));
    }

    #[test]
    fn member_limits_are_two_to_thirty_two() {
        let dir = tempfile::tempdir().unwrap();
        for count in [0, 1] {
            let error = create_cluster_set(dir.path(), "set", &pins(count)).unwrap_err();
            assert!(reason(error).contains("at least 2"), "{count} members");
        }
        assert!(!dir.path().join(SETTINGS_FILE).exists());
        create_cluster_set(dir.path(), "two", &pins(2)).unwrap();
        let settings = create_cluster_set(dir.path(), "full", &pins(32)).unwrap();
        assert_eq!(names(&settings), ["two", "full"]);
        let error = create_cluster_set(dir.path(), "large", &pins(33)).unwrap_err();
        assert_eq!(reason(error), "a cluster set holds at most 32 clusters");
        assert_eq!(
            load_cluster_sets(dir.path()).unwrap(),
            settings.cluster_sets
        );
    }

    #[test]
    fn a_set_refuses_bad_names_and_members() {
        assert!(ClusterSet::new("", pins(2)).is_err());
        assert!(ClusterSet::new("bad\nname", pins(2)).is_err());
        assert!(ClusterSet::new(&"x".repeat(MAX_CUSTOM_NAME_CHARS + 1), pins(2)).is_err());

        let same_context = vec![
            ClusterPin::new("a", "https://one"),
            ClusterPin::new("a", "https://two"),
        ];
        assert!(ClusterSet::new("set", same_context).is_err());
        let no_server = vec![ClusterPin::new("a", " "), ClusterPin::new("b", "https://b")];
        assert!(ClusterSet::new("set", no_server).is_err());
    }

    #[test]
    fn duplicate_names_are_refused_on_create_and_rename() {
        let dir = tempfile::tempdir().unwrap();
        create_cluster_set(dir.path(), "Prod EU", &pins(2)).unwrap();
        create_cluster_set(dir.path(), "staging", &pins(2)).unwrap();

        let error = create_cluster_set(dir.path(), "prod-eu", &pins(3)).unwrap_err();
        assert!(reason(error).contains("already"));
        let staging = load_cluster_sets(dir.path()).unwrap()[1].id.clone();
        let error = rename_cluster_set(dir.path(), &staging, "PROD eu").unwrap_err();
        assert!(reason(error).contains("already"));

        let settings = load_settings(dir.path()).unwrap();
        assert_eq!(names(&settings), ["Prod EU", "staging"]);
    }

    #[test]
    fn rename_keeps_members_and_may_recase_its_own_name() {
        let dir = tempfile::tempdir().unwrap();
        create_cluster_set(dir.path(), "prod", &pins(4)).unwrap();
        let id = settings_id(dir.path());
        let settings = rename_cluster_set(dir.path(), &id, "Prod").unwrap();
        assert_eq!(names(&settings), ["Prod"]);
        let settings = rename_cluster_set(dir.path(), &id, "live").unwrap();
        assert_eq!(names(&settings), ["live"]);
        assert_eq!(settings.cluster_sets[0].id, id, "a rename keeps the id");
        assert_eq!(settings.cluster_sets[0].members, pins(4));

        let error = rename_cluster_set(dir.path(), "gone", "other").unwrap_err();
        assert!(reason(error).contains("no longer exists"));
    }

    fn settings_id(dir: &Path) -> String {
        load_cluster_sets(dir).unwrap()[0].id.clone()
    }

    // The set a dialog was opened on was renamed and its name reused: the change reaches neither.
    #[test]
    fn a_stale_id_changes_no_set_that_took_the_name() {
        let dir = tempfile::tempdir().unwrap();
        create_cluster_set(dir.path(), "prod", &pins(2)).unwrap();
        let stale = settings_id(dir.path());
        delete_cluster_set(dir.path(), &stale).unwrap();
        create_cluster_set(dir.path(), "prod", &pins(3)).unwrap();

        let settings = delete_cluster_set(dir.path(), &stale).unwrap();
        assert_eq!(names(&settings), ["prod"]);
        assert_eq!(settings.cluster_sets[0].members, pins(3));
        assert!(rename_cluster_set(dir.path(), &stale, "other").is_err());
        assert_eq!(names(&load_settings(dir.path()).unwrap()), ["prod"]);
    }

    const SHADOWED: &str = r#"
[[cluster_sets]]
id = "first"
name = "prod"
members = [{ context = "a", server = "https://a" }, { context = "b", server = "https://b" }]

[[cluster_sets]]
id = "second"
name = "PROD"
members = [{ context = "c", server = "https://c" }, { context = "d", server = "https://d" }]

[[cluster_sets]]
id = "third"
name = "prod"
members = [{ context = "only-one", server = "https://e" }]
"#;

    #[test]
    fn delete_keeps_a_distinct_set_under_the_same_name() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), SHADOWED);
        let settings = delete_cluster_set(dir.path(), "first").unwrap();
        assert_eq!(names(&settings), ["PROD"]);
        assert_eq!(settings.cluster_sets[0].id, "second");
        assert!(
            read(dir.path()).contains("only-one"),
            "unusable entry stays"
        );
    }

    #[test]
    fn rename_keeps_a_distinct_set_under_the_old_name() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), SHADOWED);
        let settings = rename_cluster_set(dir.path(), "first", "live").unwrap();
        assert_eq!(names(&settings), ["live", "PROD"]);
        assert_eq!(settings.cluster_sets[0].members[0].context, "a");
        assert_eq!(settings.cluster_sets[1].members[0].context, "c");
        assert!(
            read(dir.path()).contains("only-one"),
            "unusable entry stays"
        );
    }

    #[test]
    fn rename_refuses_a_name_only_a_hidden_entry_holds() {
        let dir = tempfile::tempdir().unwrap();
        let text = format!(
            "{SHADOWED}\n[[cluster_sets]]\nid = \"other\"\nname = \"keep\"\nmembers = [{{ context = \"a\", server = \"https://a\" }}, {{ context = \"c\", server = \"https://c\" }}]\n"
        );
        write(dir.path(), &text);
        let error = rename_cluster_set(dir.path(), "other", "PROD").unwrap_err();
        assert!(reason(error).contains("already"));
        // Its own name in another case is fine, with a hidden entry under it.
        let settings = rename_cluster_set(dir.path(), "first", "Prod").unwrap();
        assert_eq!(names(&settings), ["Prod", "keep"]);
    }

    #[test]
    fn editing_members_keeps_the_id_name_and_untouched_entries() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            r#"
[[cluster_sets]]
id = "one"
name = "prod"
members = [{ context = "ctx-0", server = "https://0.example:6443", note = "kept" }, { context = "ctx-1", server = "https://1.example:6443" }]
"#,
        );
        let settings = set_cluster_set_members(dir.path(), "one", &pins(2), &pins(3)).unwrap();
        assert_eq!(settings.cluster_sets[0].id, "one");
        assert_eq!(settings.cluster_sets[0].name, "prod");
        assert_eq!(settings.cluster_sets[0].members, pins(3));
        assert!(read(dir.path()).contains("kept"));

        let two = vec![pins(3)[0].clone(), pins(3)[2].clone()];
        let settings = set_cluster_set_members(dir.path(), "one", &pins(3), &two).unwrap();
        assert_eq!(settings.cluster_sets[0].members, two);
    }

    #[test]
    fn editing_members_keeps_the_limits_and_refuses_a_stale_edit() {
        let dir = tempfile::tempdir().unwrap();
        create_cluster_set(dir.path(), "set", &pins(2)).unwrap();
        let id = settings_id(dir.path());
        let before = read(dir.path());
        for (count, message) in [(1, "at least 2"), (33, "at most 32")] {
            let error = set_cluster_set_members(dir.path(), &id, &pins(2), &pins(count));
            assert!(
                reason(error.unwrap_err()).contains(message),
                "{count} members"
            );
        }
        let twice = vec![pins(2)[0].clone(), pins(2)[0].clone()];
        assert!(set_cluster_set_members(dir.path(), &id, &pins(2), &twice).is_err());
        let error = set_cluster_set_members(dir.path(), &id, &pins(3), &pins(4)).unwrap_err();
        assert!(reason(error).contains("changed since"));
        let error = set_cluster_set_members(dir.path(), "gone", &pins(2), &pins(3)).unwrap_err();
        assert!(reason(error).contains("no longer exists"));
        // The same edit twice: the second finds it done.
        set_cluster_set_members(dir.path(), &id, &pins(2), &pins(2)).unwrap();
        assert_eq!(read(dir.path()), before);
    }

    #[test]
    fn deleting_a_set_that_is_not_there_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let text = "# a comment\nappearance = \"dark\"\n";
        write(dir.path(), text);
        delete_cluster_set(dir.path(), "gone").unwrap();
        delete_cluster_set(dir.path(), "bad\nname").unwrap();
        assert_eq!(read(dir.path()), text);
    }

    #[test]
    fn a_delete_that_loses_the_race_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();

        let settings = delete_cluster_set(dir.path(), "gone").unwrap();
        assert!(settings.cluster_sets.is_empty());
        assert!(
            !dir.path().join(SETTINGS_FILE).exists(),
            "a removed file is not recreated"
        );

        let text = "# a comment\nprotect_local_clusters = true\n\n[[cluster_sets]]\nid = \"keep\"\nname = \"keep\"\nmembers = [{ context = \"a\", server = \"https://a\" }, { context = \"b\", server = \"https://b\" }]\n";
        write(dir.path(), text);
        let settings = delete_cluster_set(dir.path(), "gone").unwrap();
        assert_eq!(names(&settings), ["keep"]);
        assert!(settings.protect_local_clusters);
        assert_eq!(read(dir.path()), text);
    }

    #[test]
    fn a_blank_server_is_missing_not_changed() {
        let set = ClusterSet::new(
            "set",
            vec![
                ClusterPin::new("empty", "https://empty:6443"),
                ClusterPin::new("spaces", "https://spaces:6443"),
            ],
        )
        .unwrap();
        let statuses = set.member_statuses(|context| match context {
            "empty" => Some(""),
            _ => Some("  \t"),
        });
        assert!(
            statuses
                .iter()
                .all(|(_, status)| *status == MemberStatus::Missing)
        );
    }

    #[test]
    fn a_repointed_member_is_changed_not_current() {
        let set = ClusterSet::new(
            "set",
            vec![
                ClusterPin::new("same", "https://same:6443"),
                ClusterPin::new("slash", "https://slash:6443"),
                ClusterPin::new("moved", "https://old:6443"),
                ClusterPin::new("gone", "https://gone:6443"),
            ],
        )
        .unwrap();
        let statuses = set.member_statuses(|context| match context {
            "same" => Some("https://same:6443"),
            "slash" => Some("https://slash:6443/"),
            "moved" => Some("https://new:6443"),
            _ => None,
        });
        let statuses: Vec<_> = statuses.into_iter().map(|(_, status)| status).collect();
        assert_eq!(
            statuses,
            [
                MemberStatus::Current,
                MemberStatus::Current,
                MemberStatus::Changed,
                MemberStatus::Missing,
            ]
        );
    }

    #[test]
    fn an_invalid_entry_costs_only_that_entry() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            r#"
appearance = "dark"
protect_local_clusters = true
cluster_sets = [
    { id = "good", name = "good", members = [{ context = "a", server = "https://a" }, { context = "b", server = "https://b" }] },
    { id = "one", name = "one member", members = [{ context = "a", server = "https://a" }] },
    { id = "none", name = "no members" },
    { id = "unnamed", members = [{ context = "a", server = "https://a" }, { context = "b", server = "https://b" }] },
    { name = "no id", members = [{ context = "a", server = "https://a" }, { context = "b", server = "https://b" }] },
    "not a table",
]
"#,
        );
        let settings = load_settings(dir.path()).unwrap();
        assert_eq!(names(&settings), ["good"]);
        assert!(settings.protect_local_clusters);
        assert_eq!(settings.appearance, crate::Appearance::Dark);

        let settings = create_cluster_set(dir.path(), "new", &pins(2)).unwrap();
        assert_eq!(names(&settings), ["good", "new"]);
        let text = read(dir.path());
        assert!(text.contains("one member") && text.contains("not a table"));
    }

    #[test]
    fn a_value_that_is_not_a_list_loads_and_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let text = "cluster_sets = 3\nprotect_local_clusters = true\n";
        write(dir.path(), text);
        let settings = load_settings(dir.path()).unwrap();
        assert!(settings.cluster_sets.is_empty());
        assert!(settings.protect_local_clusters);

        let error = create_cluster_set(dir.path(), "set", &pins(2)).unwrap_err();
        assert!(reason(error).contains("not a list"));
        assert_eq!(read(dir.path()), text);
    }

    #[test]
    fn saving_keeps_protection_and_trust_settings() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "protect_local_clusters = true\n");
        set_trusted(dir.path(), "trusted", Some("https://trusted")).unwrap();

        create_cluster_set(dir.path(), "first", &pins(2)).unwrap();
        let id = settings_id(dir.path());
        rename_cluster_set(dir.path(), &id, "second").unwrap();
        create_cluster_set(dir.path(), "third", &pins(3)).unwrap();
        let settings = delete_cluster_set(dir.path(), &id).unwrap();

        assert_eq!(names(&settings), ["third"]);
        assert!(settings.protect_local_clusters);
        assert!(
            settings
                .trust("trusted", Some("https://trusted"))
                .is_trusted()
        );
    }

    #[test]
    fn concurrent_saves_all_land() {
        let dir = tempfile::tempdir().unwrap();
        std::thread::scope(|threads| {
            for i in 0..4 {
                let dir = dir.path();
                threads.spawn(move || {
                    create_cluster_set(dir, &format!("set {i}"), &pins(2)).unwrap();
                });
            }
        });
        assert_eq!(load_cluster_sets(dir.path()).unwrap().len(), 4);
    }
}
