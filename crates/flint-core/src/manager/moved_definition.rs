//! A context whose definition moved to another file of a kubeconfig folder. A file dropped in the
//! folder can take a context over by its name alone, so the context waits until a person connects
//! it again: nothing connects it by itself, whether it is selected, in the open set or kept
//! watching, and its session unlock ends. An edit within one file, or a move to a file listed by
//! itself, connects again as before.
//!
//! That it waits is a change nobody answered, as an edited sign-in is
//! ([`super::changed_sign_in`]), with the file it moved to. Its background watch is kept apart: only
//! confirming the watch, or choosing the cluster, lets that go on.

// module-tests: kubeconfig_folder_tests.rs

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use super::ClusterManager;
use crate::ClusterId;
use crate::cluster::context_fingerprint;
use crate::kubeconfig::{ContextInfo, LoadedKubeconfig};

/// A definition, and the files its context, cluster and user entries came from.
struct Origin {
    definition: Option<u64>,
    files: [Option<PathBuf>; 3],
}

impl Origin {
    fn of(loaded: &LoadedKubeconfig, info: &ContextInfo) -> Self {
        let source = |name: &Option<String>, sources: &HashMap<String, PathBuf>| {
            name.as_ref().and_then(|name| sources.get(name)).cloned()
        };
        Origin {
            definition: context_fingerprint(&loaded.merged, &info.name),
            files: [
                Some(info.source.clone()),
                source(&info.cluster, &loaded.cluster_sources),
                source(&info.user, &loaded.user_sources),
            ],
        }
    }

    /// The file for which `member` holds that gives this definition an entry another file gave
    /// `before`. None if the definition is the same.
    fn moved_to(&self, before: &Origin, member: impl Fn(&Path) -> bool) -> Option<PathBuf> {
        if self.definition == before.definition {
            return None;
        }
        self.files
            .iter()
            .zip(&before.files)
            .filter(|(now, before)| now != before)
            .find_map(|(now, _)| now.clone().filter(|file| member(file)))
    }
}

/// Where each context's definition came from, and whose background watch waits for a person.
#[derive(Default)]
pub(super) struct MovedDefinitions {
    /// From the last load that confirmed it, or the first that showed it. Kept when a context
    /// goes, since it may come back from another file.
    seen: HashMap<ClusterId, Origin>,
    /// The contexts whose definition moved and whose background watch waits for a person.
    unwatched: HashSet<ClusterId>,
}

impl MovedDefinitions {
    /// Whether `id`'s background watch waits for a person.
    pub(super) fn holds_watch(&self, id: &str) -> bool {
        self.unwatched.contains(id)
    }

    /// The person confirmed watching `id` on the definition it shows, or chose the cluster.
    pub(super) fn lift_watch(&mut self, id: &str) {
        self.unwatched.remove(id);
    }
}

impl ClusterManager {
    /// Holds each context whose definition `loaded`, just recorded, confirms to have moved to
    /// another file of a folder. A definition an unreadable file could still change is not judged.
    pub(super) fn hold_moved_definitions(&mut self, loaded: &LoadedKubeconfig) {
        let listed = &self.kubeconfig_paths;
        let member = |file: &Path| {
            !listed.iter().any(|path| path == file)
                && (file.parent()).is_some_and(|dir| loaded.folders.iter().any(|f| f == dir))
        };
        let mut moved = Vec::new();
        for info in &loaded.contexts {
            let now = Origin::of(loaded, info);
            if self.contexts.provisional(&info.name) {
                self.moved.seen.entry(info.name.clone()).or_insert(now);
                continue;
            }
            let before = self.moved.seen.get(&info.name);
            if let Some(file) = before.and_then(|before| now.moved_to(before, member)) {
                moved.push((info.name.clone(), file));
            }
            self.moved.seen.insert(info.name.clone(), now);
        }
        for (id, file) in moved {
            self.unlocks.lock(&id);
            self.moved.unwatched.insert(id.clone());
            self.unanswered.entry(id).or_default().moved_to = Some(file);
        }
    }
}
