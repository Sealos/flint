//! UI state kept in `state.toml`: the namespace filter and the last open kind of each cluster,
//! expanded navigation rows, list sorts and column widths, the ReplicaSet revision preference, and
//! pane sizes.
//!
//! The file is read once at startup and written whole after each change, off the UI thread.
//! The app is its only writer.

use std::collections::BTreeSet;
use std::path::PathBuf;

use flint_core::redact::safe_error_summary;
use flint_core::settings::{
    self, HomeLayout, ListSort, ListWidths, PaneWidths, SavedColumnWidths, State,
};
use jiff::Timestamp;

pub struct UiState {
    dir: PathBuf,
    state: State,
}

impl UiState {
    /// Loads `state.toml` from `dir`. A missing file means defaults; an unreadable one is
    /// logged and treated as defaults too (the next change overwrites it).
    pub fn load(dir: PathBuf) -> Self {
        let state = match settings::load_state(&dir) {
            Ok(state) => state,
            Err(e) => {
                tracing::warn!(
                    "using default UI state: {}",
                    safe_error_summary(&e.to_string())
                );
                State::default()
            }
        };
        UiState { dir, state }
    }

    /// The namespaces `cluster` is filtered to. Empty means all namespaces.
    pub fn namespace_filter(&self, cluster: &str) -> &[String] {
        self.state
            .namespace_filters
            .get(cluster)
            .map_or(&[], Vec::as_slice)
    }

    /// Remembers `cluster`'s namespace filter. Returns what to save, or `None` if nothing
    /// changed.
    pub fn set_namespace_filter(
        &mut self,
        cluster: &str,
        namespaces: Vec<String>,
    ) -> Option<(PathBuf, State)> {
        let namespaces = normalize(namespaces);
        if self.namespace_filter(cluster) == namespaces.as_slice() {
            return None;
        }
        if namespaces.is_empty() {
            self.state.namespace_filters.remove(cluster);
        } else {
            self.state
                .namespace_filters
                .insert(cluster.to_owned(), namespaces);
        }
        Some(self.to_save())
    }

    /// The kind (id) last open on `cluster`.
    pub fn last_view(&self, cluster: &str) -> Option<&str> {
        self.state.last_views.get(cluster).map(String::as_str)
    }

    /// Remembers the kind open on `cluster`. Returns what to save, or `None` if nothing changed.
    pub fn set_last_view(&mut self, cluster: &str, kind: &str) -> Option<(PathBuf, State)> {
        if self.last_view(cluster) == Some(kind) {
            return None;
        }
        self.state
            .last_views
            .insert(cluster.to_owned(), kind.to_owned());
        Some(self.to_save())
    }

    /// The navigation's expanded more rows on `cluster`.
    pub fn nav_more(&self, cluster: &str) -> BTreeSet<String> {
        self.state
            .nav_more
            .get(cluster)
            .cloned()
            .unwrap_or_default()
    }

    /// Remembers the expanded more rows. Returns what to save, or `None` if nothing changed.
    pub fn set_nav_more(
        &mut self,
        cluster: &str,
        expanded: BTreeSet<String>,
    ) -> Option<(PathBuf, State)> {
        if expanded.is_empty() {
            self.state.nav_more.remove(cluster)?;
        } else {
            if self.state.nav_more.get(cluster) == Some(&expanded) {
                return None;
            }
            self.state.nav_more.insert(cluster.to_owned(), expanded);
        }
        Some(self.to_save())
    }

    /// The sort remembered for `kind`'s list on `cluster`, if any.
    pub fn list_sort(&self, cluster: &str, kind: &str) -> Option<&ListSort> {
        self.state.list_sorts.get(cluster)?.get(kind)
    }

    /// Remembers the sort of `kind`'s list on `cluster` (`None`: the default order). Returns
    /// what to save, or `None` if nothing changed.
    pub fn set_list_sort(
        &mut self,
        cluster: &str,
        kind: &str,
        sort: Option<ListSort>,
    ) -> Option<(PathBuf, State)> {
        if self.list_sort(cluster, kind) == sort.as_ref() {
            return None;
        }
        match sort {
            Some(sort) => {
                self.state
                    .list_sorts
                    .entry(cluster.to_owned())
                    .or_default()
                    .insert(kind.to_owned(), sort);
            }
            None => {
                if let Some(kinds) = self.state.list_sorts.get_mut(cluster) {
                    kinds.remove(kind);
                    if kinds.is_empty() {
                        self.state.list_sorts.remove(cluster);
                    }
                }
            }
        }
        Some(self.to_save())
    }

    /// Whether the Replica Sets list shows old revisions on `cluster`.
    pub fn show_old_revisions(&self, cluster: &str) -> bool {
        self.state.show_old_revisions.contains(cluster)
    }

    /// Remembers the revision preference. Returns what to save when it changes.
    pub fn set_show_old_revisions(
        &mut self,
        cluster: &str,
        show: bool,
    ) -> Option<(PathBuf, State)> {
        if self.show_old_revisions(cluster) == show {
            return None;
        }
        if show {
            self.state.show_old_revisions.insert(cluster.to_owned());
        } else {
            self.state.show_old_revisions.remove(cluster);
        }
        Some(self.to_save())
    }

    /// The column widths remembered for `kind`'s list on `cluster`: empty if none.
    pub fn list_widths(&self, cluster: &str, kind: &str) -> SavedColumnWidths {
        widths_of(&self.state.list_widths, cluster, kind)
    }

    /// Remembers the column widths of `kind`'s list on `cluster`. Returns what to save, or
    /// `None` if nothing changed.
    pub fn set_list_widths(
        &mut self,
        cluster: &str,
        kind: &str,
        widths: SavedColumnWidths,
    ) -> Option<(PathBuf, State)> {
        remember_widths(&mut self.state.list_widths, cluster, kind, widths)?;
        Some(self.to_save())
    }

    /// The column widths remembered for `kind`'s combined list over the clusters of `set` (see
    /// [`set_key`]): empty if none.
    pub fn set_widths(&self, set: &str, kind: &str) -> SavedColumnWidths {
        widths_of(&self.state.set_list_widths, set, kind)
    }

    /// Remembers the column widths of `kind`'s combined list over `set`. Returns what to save,
    /// or `None` if nothing changed.
    pub fn remember_set_widths(
        &mut self,
        set: &str,
        kind: &str,
        widths: SavedColumnWidths,
    ) -> Option<(PathBuf, State)> {
        remember_widths(&mut self.state.set_list_widths, set, kind, widths)?;
        Some(self.to_save())
    }

    /// The saved pane sizes and which side panes are collapsed.
    pub fn panes(&self) -> PaneWidths {
        self.state.panes
    }

    /// Remembers pane sizes and collapse state. Returns what to save if anything changed.
    pub fn set_panes(&mut self, panes: PaneWidths) -> Option<(PathBuf, State)> {
        if self.state.panes == panes {
            return None;
        }
        self.state.panes = panes;
        Some(self.to_save())
    }

    /// The saved Home layout preference (`None` = auto based on cluster count).
    pub fn home_layout(&self) -> Option<HomeLayout> {
        self.state.home_layout
    }

    /// Remembers the Home layout preference. Returns what to save if anything changed.
    pub fn set_home_layout(&mut self, layout: Option<HomeLayout>) -> Option<(PathBuf, State)> {
        if self.state.home_layout == layout {
            return None;
        }
        self.state.home_layout = layout;
        Some(self.to_save())
    }

    /// When the user last looked at Flint, for Home's "Since you last looked" summary.
    pub fn last_looked_at(&self) -> Option<Timestamp> {
        self.state.last_looked_at
    }

    /// Remembers when the user last looked at Flint. Returns what to save if anything changed.
    pub fn set_last_looked_at(&mut self, at: Option<Timestamp>) -> Option<(PathBuf, State)> {
        if self.state.last_looked_at == at {
            return None;
        }
        self.state.last_looked_at = at;
        Some(self.to_save())
    }

    /// Everything to write, changed or not: for a save that must not be lost.
    pub fn snapshot(&self) -> (PathBuf, State) {
        self.to_save()
    }

    fn to_save(&self) -> (PathBuf, State) {
        (self.dir.clone(), self.state.clone())
    }
}

/// The widths saved under `scope` and `kind`: empty if none.
fn widths_of(all: &ListWidths, scope: &str, kind: &str) -> SavedColumnWidths {
    all.get(scope)
        .and_then(|kinds| kinds.get(kind))
        .cloned()
        .unwrap_or_default()
}

/// Saves `widths` under `scope` and `kind`. `None` if there are none or they did not change.
fn remember_widths(
    all: &mut ListWidths,
    scope: &str,
    kind: &str,
    widths: SavedColumnWidths,
) -> Option<()> {
    if widths.is_empty() || widths_of(all, scope, kind) == widths {
        return None;
    }
    all.entry(scope.to_owned())
        .or_default()
        .insert(kind.to_owned(), widths);
    Some(())
}

/// The key a cluster set's combined lists are saved under: its members' context names, sorted,
/// as a JSON array, so no name (commas and all) runs into another.
pub fn set_key<'a>(contexts: impl IntoIterator<Item = &'a str>) -> String {
    let mut contexts: Vec<&str> = contexts.into_iter().collect();
    contexts.sort_unstable();
    contexts.dedup();
    serde_json::to_string(&contexts).expect("strings serialize")
}

/// Sorted, without duplicates or empty names.
pub fn normalize(mut namespaces: Vec<String>) -> Vec<String> {
    namespaces.retain(|n| !n.is_empty());
    namespaces.sort();
    namespaces.dedup();
    namespaces
}

/// Writes `state` to `dir`. Blocking; call it on a background thread.
pub fn save((dir, state): (PathBuf, State)) {
    if let Err(e) = settings::save_state(&dir, &state) {
        tracing::warn!("could not save UI state: {e}");
    }
}

/// The namespace filter after toggling `namespace` in `current`. Empty means all namespaces.
pub fn toggle_namespace(current: &[String], namespace: &str) -> Vec<String> {
    let mut next: Vec<String> = current.to_vec();
    if let Some(i) = next.iter().position(|n| n == namespace) {
        next.remove(i);
    } else {
        next.push(namespace.to_owned());
    }
    normalize(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_revisions_default_to_hidden_and_remember_each_cluster_across_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let mut ui = UiState::load(dir.path().to_owned());
        assert!(!ui.show_old_revisions("dev"));
        assert!(ui.set_show_old_revisions("dev", false).is_none());

        save(ui.set_show_old_revisions("dev", true).unwrap());
        assert!(ui.set_show_old_revisions("dev", true).is_none());
        let mut ui = UiState::load(dir.path().to_owned());
        assert!(ui.show_old_revisions("dev"));
        assert!(!ui.show_old_revisions("prod"));

        save(ui.set_show_old_revisions("prod", true).unwrap());
        save(ui.set_show_old_revisions("dev", false).unwrap());
        let ui = UiState::load(dir.path().to_owned());
        assert!(!ui.show_old_revisions("dev"));
        assert!(ui.show_old_revisions("prod"));
    }

    // covers UP-21
    #[test]
    fn namespace_filter_is_remembered_per_cluster_across_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let mut ui = UiState::load(dir.path().to_owned());
        assert!(ui.namespace_filter("kind-flint-dev").is_empty());

        let save_now = ui
            .set_namespace_filter(
                "kind-flint-dev",
                vec!["demo".into(), "kube-system".into(), "demo".into()],
            )
            .expect("changed");
        save(save_now);
        assert!(
            ui.set_namespace_filter("kind-flint-dev", vec!["kube-system".into(), "demo".into()])
                .is_none(),
            "same set in another order is no change"
        );

        let reloaded = UiState::load(dir.path().to_owned());
        assert_eq!(
            reloaded.namespace_filter("kind-flint-dev"),
            ["demo", "kube-system"]
        );
        assert!(reloaded.namespace_filter("other").is_empty());

        // Back to all namespaces removes the entry.
        let mut ui = reloaded;
        save(ui.set_namespace_filter("kind-flint-dev", vec![]).unwrap());
        let reloaded = UiState::load(dir.path().to_owned());
        assert!(reloaded.namespace_filter("kind-flint-dev").is_empty());
        let text = std::fs::read_to_string(dir.path().join(settings::STATE_FILE)).unwrap();
        assert!(!text.contains("kind-flint-dev"), "{text}");
    }

    // covers UP-21
    #[test]
    fn toggling_adds_and_removes_one_namespace() {
        let one = toggle_namespace(&[], "demo");
        assert_eq!(one, ["demo"]);
        let two = toggle_namespace(&one, "default");
        assert_eq!(two, ["default", "demo"]);
        assert_eq!(toggle_namespace(&two, "demo"), ["default"]);
        assert!(toggle_namespace(&["demo".into()], "demo").is_empty());
    }

    // covers UP-24
    #[test]
    fn last_view_and_pane_widths_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let mut ui = UiState::load(dir.path().to_owned());
        assert_eq!(ui.last_view("kind-flint-dev"), None);
        save(
            ui.set_last_view("kind-flint-dev", "deployments.apps")
                .unwrap(),
        );
        assert!(
            ui.set_last_view("kind-flint-dev", "deployments.apps")
                .is_none()
        );
        let panes = PaneWidths {
            clusters: Some(200),
            navigation: Some(260),
            detail: None,
            dock: Some(240),
            ..Default::default()
        };
        save(ui.set_panes(panes).unwrap());
        assert!(ui.set_panes(panes).is_none());

        let reloaded = UiState::load(dir.path().to_owned());
        assert_eq!(
            reloaded.last_view("kind-flint-dev"),
            Some("deployments.apps")
        );
        assert_eq!(reloaded.last_view("other"), None);
        assert_eq!(reloaded.panes(), panes);
    }

    #[test]
    fn nav_more_is_remembered_per_cluster_and_empty_expansions_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let mut ui = UiState::load(dir.path().to_owned());
        let cluster = "kind-dev";
        let expanded = BTreeSet::from([
            "Workloads".to_owned(),
            settings::EMPTY_GROUPS_KEY.to_owned(),
        ]);
        assert!(ui.nav_more(cluster).is_empty());
        save(ui.set_nav_more(cluster, expanded.clone()).unwrap());

        let mut ui = UiState::load(dir.path().to_owned());
        assert_eq!(ui.nav_more(cluster), expanded);
        assert!(ui.nav_more("other").is_empty());
        assert!(ui.set_nav_more(cluster, expanded).is_none());
        save(ui.set_nav_more(cluster, BTreeSet::new()).unwrap());
        assert!(
            UiState::load(dir.path().to_owned())
                .nav_more(cluster)
                .is_empty()
        );
        assert!(
            !std::fs::read_to_string(dir.path().join(settings::STATE_FILE))
                .unwrap()
                .contains("nav_more")
        );
    }

    #[test]
    fn list_widths_are_remembered_per_cluster_and_kind_across_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let mut ui = UiState::load(dir.path().to_owned());
        let arn = "arn:aws:eks:eu-north-1:123456789012:cluster/payments";
        let widths: SavedColumnWidths = [("flint:name".to_owned(), 40)].into();
        save(ui.set_list_widths(arn, "pods", widths.clone()).unwrap());
        assert!(ui.set_list_widths(arn, "pods", widths.clone()).is_none());
        // Nothing measured is not worth saving.
        assert!(
            ui.set_list_widths(arn, "nodes", SavedColumnWidths::new())
                .is_none()
        );
        let wider: SavedColumnWidths = [("flint:name".to_owned(), 44)].into();
        save(ui.set_list_widths(arn, "pods", wider.clone()).unwrap());

        let reloaded = UiState::load(dir.path().to_owned());
        assert_eq!(reloaded.list_widths(arn, "pods"), wider);
        assert!(reloaded.list_widths(arn, "nodes").is_empty());
        assert!(reloaded.list_widths("other", "pods").is_empty());
    }

    #[test]
    fn set_list_widths_are_remembered_per_set_and_kind_apart_from_cluster_ones() {
        let dir = tempfile::tempdir().unwrap();
        let mut ui = UiState::load(dir.path().to_owned());
        let set = set_key(["kind-b", "kind-a", "kind-b"]);
        assert_eq!(set, r#"["kind-a","kind-b"]"#);
        assert_ne!(set_key(["a,b", "c"]), set_key(["a", "b,c"]));
        let widths: SavedColumnWidths = [("flint:name".to_owned(), 40)].into();
        save(
            ui.remember_set_widths(&set, "pods", widths.clone())
                .unwrap(),
        );
        assert!(
            ui.remember_set_widths(&set, "pods", widths.clone())
                .is_none()
        );
        let reloaded = UiState::load(dir.path().to_owned());
        assert_eq!(reloaded.set_widths(&set, "pods"), widths);
        assert!(reloaded.set_widths(&set, "nodes").is_empty());
        assert!(reloaded.set_widths("kind-a", "pods").is_empty());
        assert!(reloaded.list_widths(&set, "pods").is_empty());
    }

    // covers UP-21
    #[test]
    fn list_sorts_are_remembered_per_cluster_and_kind_across_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let mut ui = UiState::load(dir.path().to_owned());
        let restarts = ListSort {
            column: "server:Restarts".into(),
            descending: true,
        };
        save(
            ui.set_list_sort("kind-flint-dev", "pods", Some(restarts.clone()))
                .unwrap(),
        );
        assert!(
            ui.set_list_sort("kind-flint-dev", "pods", Some(restarts.clone()))
                .is_none()
        );
        let age = ListSort {
            column: "flint:age".into(),
            descending: false,
        };
        save(
            ui.set_list_sort("kind-flint-dev", "deployments.apps", Some(age.clone()))
                .unwrap(),
        );

        let mut reloaded = UiState::load(dir.path().to_owned());
        assert_eq!(
            reloaded.list_sort("kind-flint-dev", "pods"),
            Some(&restarts)
        );
        assert_eq!(
            reloaded.list_sort("kind-flint-dev", "deployments.apps"),
            Some(&age)
        );
        assert_eq!(reloaded.list_sort("other", "pods"), None);
        assert_eq!(reloaded.list_sort("kind-flint-dev", "namespaces"), None);

        // Back to the default order forgets it; the last one gone drops the cluster's entry.
        save(
            reloaded
                .set_list_sort("kind-flint-dev", "pods", None)
                .unwrap(),
        );
        assert!(
            reloaded
                .set_list_sort("kind-flint-dev", "pods", None)
                .is_none()
        );
        save(
            reloaded
                .set_list_sort("kind-flint-dev", "deployments.apps", None)
                .unwrap(),
        );
        let reloaded = UiState::load(dir.path().to_owned());
        assert_eq!(reloaded.list_sort("kind-flint-dev", "pods"), None);
        let text = std::fs::read_to_string(dir.path().join(settings::STATE_FILE)).unwrap();
        assert!(!text.contains("kind-flint-dev"), "{text}");
    }

    #[test]
    fn home_layout_persists_across_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let mut ui = UiState::load(dir.path().to_owned());
        assert_eq!(ui.home_layout(), None);
        assert!(ui.set_home_layout(None).is_none());

        save(ui.set_home_layout(Some(HomeLayout::Compact)).unwrap());
        assert!(ui.set_home_layout(Some(HomeLayout::Compact)).is_none());
        let mut reloaded = UiState::load(dir.path().to_owned());
        assert_eq!(reloaded.home_layout(), Some(HomeLayout::Compact));

        save(reloaded.set_home_layout(Some(HomeLayout::Cards)).unwrap());
        let mut reloaded = UiState::load(dir.path().to_owned());
        assert_eq!(reloaded.home_layout(), Some(HomeLayout::Cards));

        save(reloaded.set_home_layout(None).unwrap());
        let reloaded = UiState::load(dir.path().to_owned());
        assert_eq!(reloaded.home_layout(), None);
        let text = std::fs::read_to_string(dir.path().join(settings::STATE_FILE)).unwrap();
        assert!(!text.contains("home_layout"), "{text}");
    }

    #[test]
    fn last_looked_at_persists_across_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let mut ui = UiState::load(dir.path().to_owned());
        assert_eq!(ui.last_looked_at(), None);
        assert!(ui.set_last_looked_at(None).is_none());

        let t1: Timestamp = "2026-12-18T14:30:00Z".parse().unwrap();
        save(ui.set_last_looked_at(Some(t1)).unwrap());
        assert!(ui.set_last_looked_at(Some(t1)).is_none());

        let mut reloaded = UiState::load(dir.path().to_owned());
        assert_eq!(reloaded.last_looked_at(), Some(t1));
        let text = std::fs::read_to_string(dir.path().join(settings::STATE_FILE)).unwrap();
        assert!(
            text.contains("last_looked_at = \"2026-12-18T14:30:00Z\""),
            "{text}"
        );

        let t2: Timestamp = "2026-12-18T16:45:12Z".parse().unwrap();
        save(reloaded.set_last_looked_at(Some(t2)).unwrap());
        let mut reloaded = UiState::load(dir.path().to_owned());
        assert_eq!(reloaded.last_looked_at(), Some(t2));

        save(reloaded.set_last_looked_at(None).unwrap());
        let reloaded = UiState::load(dir.path().to_owned());
        assert_eq!(reloaded.last_looked_at(), None);
        let text = std::fs::read_to_string(dir.path().join(settings::STATE_FILE)).unwrap();
        assert!(!text.contains("last_looked_at"), "{text}");
    }

    #[test]
    fn unreadable_state_falls_back_to_defaults() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(settings::STATE_FILE), "not = [valid").unwrap();
        let ui = UiState::load(dir.path().to_owned());
        assert!(ui.namespace_filter("x").is_empty());
    }
}
