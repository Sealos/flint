//! Finding things across an open cluster set: its namespace filter, and what the resource
//! switcher (Cmd-P) and Open Kind… list. Everything here reads what the core already holds, so it
//! sends nothing to any cluster.

use std::collections::BTreeSet;
use std::sync::Arc;

use flint_core::handle::AdmittedMember;
use flint_core::{NavEntry, WatchMode};
use gpui_kit::*;

use super::super::super::palette::{Choice, CommandPalette, SwitcherScope};
use super::super::super::switcher_model::{Index, Member};
use super::super::keys::SwitcherKey;
use super::{RunningSet, Workspace};

impl Workspace {
    /// Whether the open cluster set is the one called `label`.
    pub(in super::super) fn set_is_open_as(&self, label: &str) -> bool {
        self.sets
            .running
            .as_ref()
            .is_some_and(|run| run.label == label)
    }

    /// The open set, while its combined list is what the main area shows.
    pub(in super::super) fn set_list_shown(&self, cx: &App) -> Option<&RunningSet> {
        self.sets
            .running
            .as_ref()
            .filter(|run| !run.covers_list() && !self.home_shown(cx))
    }

    /// Whether the set's header offers its namespace filter: its list is shown, of a kind that
    /// any member that serves it has in namespaces (whichever member comes first).
    pub(in super::super) fn set_namespace_filter_shown(&self, cx: &App) -> bool {
        self.set_list_shown(cx).is_some_and(|run| {
            let scopes: Vec<bool> = run
                .current_members()
                .filter_map(|m| self.set_object_entry(m.context(), run.kind.as_str(), cx))
                .map(|entry| entry.namespaced)
                .collect();
            scopes.is_empty() || scopes.contains(&true)
        })
    }

    /// The open set's namespace filter (empty: all namespaces); `None` with no set open.
    pub(in super::super) fn open_set_filter(&self, cx: &App) -> Option<Vec<String>> {
        let run = self.sets.running.as_ref()?;
        Some(run.list.read(cx).namespaces().to_vec())
    }

    /// Narrows the open set's list to `namespaces`. It stays with that list as the kind changes,
    /// is not saved, and changes no cluster's own filter or watches.
    pub(in super::super) fn set_set_namespaces(
        &mut self,
        namespaces: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(run) = &self.sets.running else {
            return;
        };
        run.list
            .update(cx, |list, cx| list.set_namespaces(namespaces, cx));
        self.refresh_problems(cx);
        cx.notify();
    }

    /// The namespaces the filter offers: the active cluster's, or, in a set, those its members'
    /// rows of the open kind are in. Any other can be typed.
    pub(in super::super) fn namespace_names(&self) -> Vec<String> {
        let Some(run) = &self.sets.running else {
            return self.namespaces.clone();
        };
        // Read once per rows: the picker draws again with every keystroke and hover.
        let mut cache = run.namespace_names.borrow_mut();
        let current = cache.snapshots.len() == run.snapshots.len()
            && cache
                .snapshots
                .iter()
                .zip(&run.snapshots)
                .all(|(a, b)| Arc::ptr_eq(a, b));
        if current {
            return cache.names.clone();
        }
        let mut names = BTreeSet::new();
        for snapshot in &run.snapshots {
            // Rows are in namespace order: each namespace is looked up once per member.
            let mut last = None;
            for row in &snapshot.rows {
                if row.namespace.as_deref() != last {
                    last = row.namespace.as_deref();
                    names.extend(last);
                }
            }
        }
        cache.names = names.into_iter().map(str::to_owned).collect();
        cache.snapshots = run.snapshots.clone();
        cache.names.clone()
    }

    /// What Open Kind… offers in a set: every kind a member serves, saying on how many when
    /// not on all.
    pub(in super::super) fn set_kind_choices(&self, cx: &App) -> Vec<Choice> {
        let Some(set) = self.nav.read(cx).set_kinds() else {
            return Vec::new();
        };
        listable(set.discovery())
            .into_iter()
            .map(|entry| {
                let badge = set.coverage(&entry.id).and_then(|c| c.badge());
                Choice {
                    value: entry.id.to_string(),
                    label: entry.label.clone(),
                    aliases: entry.aliases().map(str::to_owned).collect(),
                    detail: Some(match badge {
                        Some(badge) => format!("{} · {badge} clusters", entry.id),
                        None => entry.id.to_string(),
                    }),
                    cluster_markers: None,
                }
            })
            .collect()
    }

    /// The set's members whose objects may be read now, as admitted and as the switcher names
    /// them.
    fn readable_members(&self, cx: &App) -> Vec<(AdmittedMember, Member)> {
        let Some(run) = &self.sets.running else {
            return Vec::new();
        };
        let names = self.cluster_names(cx);
        run.members
            .iter()
            .filter(|m| self.set_row_refusal(m.context(), cx).is_none())
            .map(|m| {
                let member = Member {
                    cluster: m.context().to_owned(),
                    shown: names.exact(m.context()),
                    server: m.server().to_owned(),
                };
                (m.clone(), member)
            })
            .collect()
    }

    /// What the resource switcher lists while a set is open: the union of its members' kinds at
    /// first (the objects come through [`Self::load_set_switcher`]). `None` with no set open.
    pub(in super::super) fn set_switcher_scope(
        &self,
        cx: &App,
    ) -> Option<(SwitcherScope, Vec<NavEntry>, SwitcherKey)> {
        let run = self.sets.running.as_ref()?;
        let entries = self
            .nav
            .read(cx)
            .set_kinds()
            .map(|set| listable(set.discovery()))
            .unwrap_or_default();
        let model = self.model.read(cx);
        let members = self.readable_members(cx);
        let discovery_failed = entries.is_empty()
            && !members.is_empty()
            && members.iter().all(|(m, _)| {
                model
                    .discovered(m.context())
                    .is_some_and(|d| d.discovery.is_none() && d.error.is_some())
            });
        let on_view = run
            .members
            .iter()
            .any(|m| model.settings.watch_mode_for(m.context()) == WatchMode::OnView);
        let slots = members
            .iter()
            .map(|(_, member)| {
                let slot = self
                    .cluster_summary(&member.cluster, cx)
                    .map(|s| s.generation);
                (member.clone(), slot)
            })
            .collect();
        let key = SwitcherKey {
            cluster: None,
            label: Some(run.label.clone()),
            generation: None,
            kinds: entries.clone(),
            discovery_failed,
            on_view,
            set: slots,
        };
        let scope = SwitcherScope {
            cluster: Some(SharedString::from(run.label.clone())),
            cluster_id: None,
            generation: None,
            index: Index::new(&entries, &[]),
            loading: !entries.is_empty() && !members.is_empty(),
            discovery_failed,
            unreadable: members.is_empty(),
            on_view,
            recent: Vec::new(),
        };
        Some((scope, entries, key))
    }

    /// Reads the objects each readable member's watches hold for `palette`, off the UI thread.
    /// A member that left its admitted server by the time they are read adds none.
    pub(in super::super) fn load_set_switcher(
        &self,
        palette: &Entity<CommandPalette>,
        entries: Vec<NavEntry>,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        let members = self.readable_members(cx);
        if entries.is_empty() || members.is_empty() {
            return Task::ready(());
        }
        let core = self.model.read(cx).core().clone();
        // All at once: a member with nothing stored yet is waited for a moment.
        let reads: Vec<_> = members
            .into_iter()
            .map(|(admitted, member)| {
                let (core, cluster) = (core.clone(), member.cluster.clone());
                let stored =
                    cx.background_spawn(async move { core.stored_snapshots(&cluster).await });
                (admitted, member, stored)
            })
            .collect();
        let scope = palette.read(cx).scope_generation();
        let palette = palette.downgrade();
        cx.spawn(async move |_, cx| {
            let mut found = Vec::with_capacity(reads.len());
            for (admitted, member, stored) in reads {
                let snapshots = stored.await;
                // After the read: rows of a replacement server can only exist once the core
                // has recorded the move, so this check sees it.
                if core.check_member(&admitted).await.is_none() {
                    found.push((member, snapshots));
                }
            }
            let index = cx
                .background_spawn(async move { Index::across(&entries, found) })
                .await;
            let _ = palette.update(cx, |p, cx| p.set_index(Arc::new(index), scope, cx));
        })
    }

    /// Brings an open switcher up to date with the set, once the update under way is done (it
    /// may be the switcher's own Enter).
    pub(in super::super) fn refresh_switcher_later(&self, cx: &mut Context<Self>) {
        if self.palette.is_none() {
            return;
        }
        let this = cx.weak_entity();
        cx.defer(move |cx| {
            let _ = this.update(cx, |ws, cx| ws.refresh_switcher(cx));
        });
    }
}

/// What the namespaces last offered were read from.
#[derive(Default)]
pub(in super::super) struct NamespaceNames {
    snapshots: Vec<Arc<flint_core::KindSnapshot>>,
    names: Vec<String>,
}

/// The kinds of `discovery` that can be listed, in navigation order.
fn listable(discovery: &flint_core::ClusterDiscovery) -> Vec<NavEntry> {
    discovery
        .navigation
        .sections
        .iter()
        .flat_map(|s| &s.entries)
        .filter(|e| e.listable)
        .cloned()
        .collect()
}

#[cfg(test)]
#[path = "workspace_set_find_tests.rs"]
mod tests;
