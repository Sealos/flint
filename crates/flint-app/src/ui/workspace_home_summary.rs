//! What the links in Home's summary lines do ([`home_summary`](crate::ui::home_summary)): filter
//! Home to the clusters a count counts, or go to a problem or a cluster's card. They only change
//! what Home shows: none of them connects a cluster, signs in or reads one.

// module-tests: workspace_home_summary_tests.rs

use flint_core::problems::ProblemSeverity;
use gpui_kit::*;

use super::super::Workspace;
use crate::ui::focus::cycle_focus_within;
use crate::ui::home;
use crate::ui::home_summary::severity_named;
use crate::ui::home_table::{CoverageFilter, HomeFilter};
use crate::ui::registry::{
    FilterHomeCoverage, FilterHomeVersion, FocusHomeCluster, ShowHomeProblems,
};
use crate::ui::version_skew::VersionFilter;

#[cfg(test)]
#[path = "workspace_home_summary_tests.rs"]
mod tests;

/// What a summary link brings into view once Home is drawn as the link left it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum HomeTarget {
    /// The Watched toolbar, with its filter, and the first cluster under it.
    Filtered,
    /// The first cluster drawn, focused.
    FirstCluster,
    Cluster(String),
    Problem(ProblemSeverity),
}

impl Workspace {
    /// The filter Home applies now.
    pub(super) fn home_filter(&self, cx: &App) -> HomeFilter {
        let query = if self.panes.clusters_collapsed {
            String::new()
        } else {
            self.cluster_filter.read(cx).value().to_string()
        };
        let saved = self.sets.saved();
        HomeFilter {
            query,
            set: self
                .home
                .filter
                .set
                .clone()
                .filter(|name| saved.iter().any(|set| set.name == *name)),
            ..self.home.filter.clone()
        }
    }

    /// Whether the summary lines are on screen: not under the alerts or a large set's dashboard,
    /// which share the page.
    fn home_summary_shown(&self, cx: &App) -> bool {
        self.home_shown(cx) && self.home.alerts.is_none() && self.home.dashboard.is_none()
    }

    /// The filter that keeps every cluster the summary counts: none, or the large set open on
    /// Home, whose members are all it counts.
    fn counted_filter(&self, cx: &App) -> HomeFilter {
        HomeFilter {
            set: self.large_home_set(cx).map(|set| set.name.clone()),
            ..HomeFilter::default()
        }
    }

    /// Makes `filter` the only one applied. The sidebar's filter, which Home follows, is cleared:
    /// it would hide some of the clusters a count counted.
    fn replace_home_filter(
        &mut self,
        filter: HomeFilter,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A collapsed sidebar's too, or it would apply again once the sidebar is back.
        if !self.cluster_filter.read(cx).value().is_empty() {
            self.cluster_filter
                .update(cx, |input, cx| input.set_value("", window, cx));
        }
        self.home.filter = filter;
        cx.notify();
    }

    /// Shows every cluster counted, the healthy ones unfolded.
    fn show_all_home_clusters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.replace_home_filter(self.counted_filter(cx), window, cx);
        self.home.healthy_expanded = true;
    }

    /// Filters to `wanted` alone, or clears it when it is what Home is filtered to. A large set
    /// open on Home stays either way.
    fn toggle_home_filter(
        &mut self,
        wanted: HomeFilter,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let counted = self.counted_filter(cx);
        let wanted = HomeFilter {
            set: counted.set.clone(),
            ..wanted
        };
        if self.home_filter(cx) == wanted {
            self.replace_home_filter(counted, window, cx);
        } else {
            self.replace_home_filter(wanted, window, cx);
            self.home.show_next = Some(HomeTarget::Filtered);
        }
    }

    pub(in crate::ui::workspace) fn filter_home_coverage(
        &mut self,
        action: &FilterHomeCoverage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.home_summary_shown(cx) {
            return;
        }
        match CoverageFilter::from_id(&action.coverage) {
            Some(CoverageFilter::All) => {
                self.show_all_home_clusters(window, cx);
                self.home.show_next = Some(HomeTarget::FirstCluster);
            }
            Some(coverage) => {
                self.toggle_home_filter(HomeFilter::by_coverage(coverage), window, cx);
            }
            None => {}
        }
    }

    pub(in crate::ui::workspace) fn filter_home_version(
        &mut self,
        action: &FilterHomeVersion,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(version) = VersionFilter::from_id(&action.version)
            && self.home_summary_shown(cx)
        {
            self.toggle_home_filter(HomeFilter::by_version(version), window, cx);
        }
    }

    /// Goes to a watched cluster's card or row, showing every cluster first if it is hidden.
    pub(in crate::ui::workspace) fn focus_home_cluster(
        &mut self,
        action: &FocusHomeCluster,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cluster = &action.cluster;
        if !self.home_summary_shown(cx)
            || !self
                .home_plan(cx)
                .watched
                .iter()
                .any(|(name, _)| name == cluster)
        {
            return;
        }
        if !self.home_view(cx).drawn_clusters().contains(cluster) {
            self.show_all_home_clusters(window, cx);
            // It is outside the large set open on Home.
            if !self.home_view(cx).drawn_clusters().contains(cluster) {
                self.replace_home_filter(HomeFilter::default(), window, cx);
            }
        }
        self.home.show_next = Some(HomeTarget::Cluster(cluster.clone()));
        cx.notify();
    }

    /// Opens Home and goes to `cluster`'s row there, for the menu bar. Selects and connects
    /// nothing. Under a dialog, Settings included, it would take the keys from it: it says so
    /// instead.
    pub(in crate::ui) fn show_home_cluster(
        &mut self,
        cluster: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if gpui_kit::component::WindowExt::has_active_dialog(window, cx) {
            self.model.update(cx, |model, cx| {
                model.last_error = Some("Close the open dialog to show this cluster.".to_owned());
                cx.notify();
            });
            return;
        }
        self.open_home(window, cx);
        // A screen over Home gives way to it now, not at the next draw: the row is looked for here.
        self.recordings_follow_main(cx);
        self.action_log_follow_main(cx);
        let action = FocusHomeCluster {
            cluster: cluster.to_owned(),
        };
        self.focus_home_cluster(&action, window, cx);
    }

    /// Goes to the first problem of a severity, showing every row first if none of it is shown.
    pub(in crate::ui::workspace) fn show_home_problems(
        &mut self,
        action: &ShowHomeProblems,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(severity) = severity_named(&action.severity) else {
            return;
        };
        if !self.home_summary_shown(cx) {
            return;
        }
        if self.home_view(cx).problems.first_shown(severity).is_none() {
            self.expand_home_problems(true);
        }
        self.home.show_next = Some(HomeTarget::Problem(severity));
        cx.notify();
    }

    /// Called as the workspace draws: once this frame is laid out, brings what a summary link
    /// asked for into view.
    pub(super) fn show_home_target(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(target) = self.home.show_next.take()
            && self.home_summary_shown(cx)
        {
            cx.defer_in(window, move |ws, window, cx| {
                ws.bring_into_view(&target, window, cx);
            });
        }
    }

    fn bring_into_view(
        &mut self,
        target: &HomeTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let first = || self.home_view(cx).drawn_clusters().into_iter().next();
        let (mut keys, cluster) = match target {
            HomeTarget::Problem(severity) => {
                let row = self
                    .home_view(cx)
                    .problems
                    .first_shown(*severity)
                    .and_then(|row| row.cloned());
                if let Some(row) = row {
                    window.focus(&row, cx);
                }
                let anchors = self.home.problem_anchors();
                home::jump(anchors.of(*severity), window, cx);
                return;
            }
            // Focus stays on the link, so activating it again clears the filter.
            HomeTarget::Filtered => (vec![home::TOOLBAR_BLOCK.to_owned()], first()),
            HomeTarget::FirstCluster => (Vec::new(), first()),
            HomeTarget::Cluster(cluster) => (Vec::new(), Some(cluster.clone())),
        };
        if let Some(cluster) = &cluster {
            if *target != HomeTarget::Filtered
                && let Some(handle) = home::cluster_handle(&self.home.blocks, cluster)
            {
                window.focus(&handle, cx);
                cycle_focus_within(&handle, true, window, cx);
            }
            keys.extend(home::cluster_blocks(cluster));
        }
        self.home.blocks.reveal(&keys, &self.home.scroll, window);
    }
}
