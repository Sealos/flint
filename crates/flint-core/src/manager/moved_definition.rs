//! A context whose definition moved to another file of a kubeconfig folder. A file dropped in the
//! folder can take a context over by its name alone, so the context waits until a person connects
//! it again: nothing connects it by itself, whether it is selected, in the open set or kept
//! watching, and its session unlock ends. An edit within one file, or a move to a file listed by
//! itself, connects again as before.
//!
//! The mark is asked where a connection starts ([`ClusterManager::ensure_connected`]), as a
//! disconnect's is, so no retry or reload has to know about it.

// module-tests: kubeconfig_folder_tests.rs

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use super::ClusterManager;
use crate::ClusterId;
use crate::cluster::{SafeErrorText, context_fingerprint};
use crate::connection::member::MemberEvent;
use crate::handle::ConnectionState;
use crate::keep_watching::sign_in_command;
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

/// Where each context's definition came from, and which contexts wait for a person.
#[derive(Default)]
pub(super) struct MovedDefinitions {
    /// From the last load that confirmed it, or the first that showed it. Kept when a context
    /// goes, since it may come back from another file.
    seen: HashMap<ClusterId, Origin>,
    /// The contexts that wait, with the file each one's definition moved to.
    waiting: HashMap<ClusterId, PathBuf>,
    /// Those whose background watch waits too. Confirming the watch lets that go on alone.
    unwatched: HashSet<ClusterId>,
}

impl MovedDefinitions {
    /// Whether nothing may connect `id` until a person does.
    pub(super) fn holds(&self, id: &str) -> bool {
        self.waiting.contains_key(id)
    }

    /// Whether `id`'s background watch waits for a person.
    pub(super) fn holds_watch(&self, id: &str) -> bool {
        self.unwatched.contains(id)
    }

    /// The person chose `id`: it may connect.
    pub(super) fn lift(&mut self, id: &str) {
        self.waiting.remove(id);
        self.unwatched.remove(id);
    }

    /// The person confirmed watching `id` on the definition it shows.
    pub(super) fn lift_watch(&mut self, id: &str) {
        self.unwatched.remove(id);
    }
}

impl ClusterManager {
    /// Why `id` waits, as shown, with the command that connecting it runs, if it runs one.
    pub(super) fn moved_reason(&self, id: &str) -> Option<SafeErrorText> {
        let file = self.moved.waiting.get(id)?;
        let command = sign_in_command(&self.kubeconfig.merged, id);
        Some(SafeErrorText::moved_to(&crate::display::file_name(file)).running(command.as_ref()))
    }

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
            self.moved.waiting.insert(id, file);
        }
        let waiting: Vec<ClusterId> = self.moved.waiting.keys().cloned().collect();
        for id in waiting {
            self.show_moved(&id);
        }
    }

    /// Makes `id`'s slot and member say that it waits for a person. A cluster nobody had
    /// connected stays as it is: selecting it connects it.
    pub(super) fn show_moved(&mut self, id: &str) {
        let Some(reason) = self.moved_reason(id) else {
            return;
        };
        let leads = self.active.as_deref() == Some(id) || self.members.contains_key(id);
        let Some(slot) = self.cluster_mut(id) else {
            return;
        };
        let was_connected = slot.reconnect || !matches!(slot.state, ConnectionState::Disconnected);
        slot.awaits_selection = true;
        slot.reconnect = false;
        if leads || was_connected {
            slot.state = ConnectionState::Failed(reason.clone());
        }
        if self.active.as_deref() == Some(id) {
            self.end_selected_retry();
        }
        self.apply_member(id, MemberEvent::Moved { reason }, Instant::now());
    }
}
