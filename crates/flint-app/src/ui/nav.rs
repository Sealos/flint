//! The discovery-driven navigation (#7): built-in kinds in fixed sections, then CRDs and
//! aggregated APIs grouped by API group, then the remaining built-ins ("Other"), each kind with
//! a subtle marker of its watch state. Every section but Workloads starts collapsed, so custom
//! resources are reachable without scrolling past every built-in kind.
//!
//! It takes focus (Tab, or a click) and is used from the keyboard too (UP-33): the arrows move a
//! cursor over the section headers and the kinds of open sections, Enter opens a kind or opens
//! and closes a section, Right opens a section and Left closes it. The cursor shows with the
//! theme's focus ring while the navigation has focus.

use std::cell::Cell;
use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;
use std::sync::Arc;

use flint_core::external_secrets::{self, Detection, EsKind};
use flint_core::settings::EMPTY_GROUPS_KEY;
use flint_core::{
    ClusterDiscovery, ClusterId, KindId, KindUse, NavEntry, NavSection, ObjectCount, SectionKind,
    SyncState, UseTracker,
};
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::scroll::{Scrollbar, ScrollbarMode};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _, StyledExt as _, Theme, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::clusters::Discovered;
use super::list::problems::{ProblemBadge, ProblemListKind};
use super::registry::{
    self, OpenClusterOverview, OpenExternalSecrets, OpenView, RetryConnection, ToggleNavSection,
};
use super::set_kinds::{MemberKinds, SetKinds};
use super::theme::status_dot;
use super::tooltip_text::beside_row;

#[path = "nav_fold.rs"]
mod fold;

use fold::{Folded, FoldedSection};

/// Which sections are open, per cluster. Sections the user never toggled follow
/// [`collapsed_by_default`].
#[derive(Debug, Default, Clone)]
pub struct Collapsed(HashMap<String, bool>);

impl Collapsed {
    pub fn is_collapsed(&self, section: &NavSection) -> bool {
        self.0
            .get(&section.title)
            .copied()
            .unwrap_or_else(|| collapsed_by_default(section))
    }

    pub fn toggle(&mut self, section: &NavSection) {
        let next = !self.is_collapsed(section);
        self.0.insert(section.title.clone(), next);
    }

    /// Opens the section titled `title`.
    pub fn open_titled(&mut self, title: &str) {
        self.0.insert(title.to_owned(), false);
    }

    /// Opens the section holding `kind`, so the open list is visible in the navigation.
    pub fn reveal(&mut self, sections: &[NavSection], kind: &KindId) {
        if let Some(section) = sections
            .iter()
            .find(|s| s.entries.iter().any(|e| e.id == *kind))
        {
            self.0.insert(section.title.clone(), false);
        }
    }
}

/// The section open by default: the kinds used most.
const OPEN_BY_DEFAULT: &str = "Workloads";

/// Every section starts collapsed except Workloads, the same rule for built-in and custom
/// sections. The section of the open kind opens on its own ([`Collapsed::reveal`]).
pub fn collapsed_by_default(section: &NavSection) -> bool {
    !(section.kind == SectionKind::BuiltIn && section.title == OPEN_BY_DEFAULT)
}

/// The marker a kind's watch state earns in the navigation. A healthy or unwatched kind gets
/// none, to keep the navigation quiet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Marker {
    Loading,
    Reconnecting,
    Failed,
}

pub fn marker(state: &SyncState) -> Option<Marker> {
    match state {
        SyncState::Loading => Some(Marker::Loading),
        // A denial is settled by its retries, and then is no fault to flag: the tooltip says it.
        s if s.is_checking_access() => Some(Marker::Loading),
        s if s.is_no_access() => None,
        SyncState::Reconnecting { .. } | SyncState::RetryingRefusal { .. } => {
            Some(Marker::Reconnecting)
        }
        SyncState::Failed { .. } => Some(Marker::Failed),
        SyncState::Idle | SyncState::Synced | SyncState::Unavailable => None,
    }
}

/// A kind's watch state in its tooltip.
fn state_text(state: Option<&SyncState>) -> String {
    match state {
        None | Some(SyncState::Idle) => "not watched".to_owned(),
        Some(SyncState::Loading) => "loading".to_owned(),
        Some(SyncState::Synced) => "live".to_owned(),
        Some(SyncState::Reconnecting { error }) => match error {
            Some(e) => format!("reconnecting: {e}"),
            None => "reconnecting".to_owned(),
        },
        Some(s @ SyncState::RetryingRefusal { error, .. }) if s.is_checking_access() => {
            format!("checking access: {error}")
        }
        Some(SyncState::RetryingRefusal { error, .. }) => format!("reconnecting: {error}"),
        Some(s @ SyncState::Failed { error, .. }) if s.is_no_access() => {
            format!("no access: {error}")
        }
        Some(SyncState::Failed { error, .. }) => format!("failed: {error}"),
        Some(SyncState::Unavailable) => "unavailable".to_owned(),
    }
}

/// The height of a section header or kind row.
const ROW_HEIGHT: f32 = 24.;

/// A row the keyboard cursor can be on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NavRow {
    Section(String),
    Kind(KindId),
    More(String),
    /// The External Secrets screen, after the kinds shown in Config & Storage.
    ExternalSecrets,
}

/// Visible rows shared by rendering and keyboard navigation.
enum TreeRow<'a> {
    Section {
        section: &'a NavSection,
        collapsed: bool,
        count: usize,
    },
    Kind(&'a NavEntry),
    More {
        key: &'a str,
        count: usize,
        expanded: bool,
    },
    ExternalSecrets,
}

impl TreeRow<'_> {
    fn nav_row(&self) -> NavRow {
        match self {
            Self::Section { section, .. } => NavRow::Section(section.title.clone()),
            Self::Kind(entry) => NavRow::Kind(entry.id.clone()),
            Self::More { key, .. } => NavRow::More((*key).into()),
            Self::ExternalSecrets => NavRow::ExternalSecrets,
        }
    }
}

/// The section the External Secrets entry is in.
pub(in crate::ui) const CONFIG_AND_STORAGE: &str = "Config & Storage";

/// What the entry is called, and its `kind` in the automation state.
pub(in crate::ui) const EXTERNAL_SECRETS_LABEL: &str = "External Secrets";
#[cfg(any(test, feature = "automation"))]
pub(in crate::ui) const EXTERNAL_SECRETS_ID: &str = "external-secrets";

/// What the navigation asks of the workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NavEvent {
    /// Open this kind's list, as clicking it does.
    Open(KindId),
    /// Open the cluster overview.
    OpenOverview,
    /// Open the External Secrets screen.
    OpenExternalSecrets,
    /// Remember the expanded more rows on this cluster.
    MoreToggled {
        cluster: ClusterId,
        expanded: BTreeSet<String>,
    },
}

pub struct NavPanel {
    cluster: Option<ClusterId>,
    discovery: Option<Arc<ClusterDiscovery>>,
    /// While a cluster set is open: what its members serve, shown instead of `discovery`.
    set: Option<SetKinds>,
    error: Option<String>,
    collapsed: HashMap<ClusterId, Collapsed>,
    /// Per cluster, those it has shared a set with: a set keeps every member's sections under
    /// one of their names.
    set_peers: HashMap<ClusterId, BTreeSet<ClusterId>>,
    states: HashMap<KindId, SyncState>,
    kinds_in_use: UseTracker,
    /// While a set is open: what each member's watches say, by member.
    member_use: HashMap<ClusterId, UseTracker>,
    /// While a set is open: each member's watch states, to say whether any member can list a kind.
    member_states: HashMap<ClusterId, HashMap<KindId, SyncState>>,
    folding: bool,
    expanded_more: HashMap<ClusterId, BTreeSet<String>>,
    /// Problem counts of the cluster or set on screen, by kind.
    problems: HashMap<KindId, ProblemBadge>,
    selected: Option<KindId>,
    /// The cluster overview is open in the main area.
    overview: bool,
    /// The cluster serves the External Secrets operator's kinds, so the navigation has its entry.
    external_secrets: bool,
    /// The External Secrets screen is open in the main area.
    external_secrets_open: bool,
    /// While a set is open: some member serves the operator's kinds, so the navigation has the
    /// entry for the set's screen.
    set_external_secrets: bool,
    scroll: ScrollHandle,
    scroll_to_selected: bool,
    /// The cluster's connection failed, so no discovery is coming.
    connection_failed: bool,
    /// It did not fail: the cluster waits for a person to connect it.
    waits_for_connect: bool,
    /// The cluster's connection is made, so discovery runs.
    connected: bool,
    /// The cluster waits for its kubeconfig to be confirmed, so no discovery is coming yet.
    awaiting_confirmation: bool,
    focus: FocusHandle,
    /// The keyboard cursor, once the arrows moved it; until then (or once its row is hidden)
    /// it is on the open kind, else the first row ([`NavPanel::cursor`]).
    cursor: Option<NavRow>,
    /// Bring the cursor's row into view on the next frame.
    scroll_to_cursor: bool,
}

impl EventEmitter<NavEvent> for NavPanel {}

fn kind_count_label(count: usize) -> String {
    let noun = if count == 1 { "kind" } else { "kinds" };
    format!("{count} {noun}")
}

fn section_total(index: usize, count: usize, theme: &Theme) -> impl IntoElement + Styled + use<> {
    plain_badge(
        ("nav-section-count", index).into(),
        count.to_string(),
        kind_count_label(count),
        theme,
    )
}

fn plain_badge(
    id: ElementId,
    text: String,
    detail: String,
    theme: &Theme,
) -> impl IntoElement + Styled + use<> {
    div()
        .id(id)
        .flex_none()
        .text_xs()
        .text_color(theme.muted_foreground)
        .font_features(super::list::tabular_figures())
        .aria_label(detail.clone())
        .child(text)
        .tooltip(move |window, cx| Tooltip::new(detail.clone()).build(window, cx))
        .test_support()
}

/// A problem count's pill, or a plain `?` when nothing could be checked.
fn problem_mark(id: String, problems: ProblemBadge, theme: &Theme) -> AnyElement {
    // Nothing found, so there is no severity to colour.
    if problems.severity.is_none() {
        plain_badge(
            SharedString::from(id).into(),
            problems.text,
            problems.detail,
            theme,
        )
        .into_any_element()
    } else {
        super::clusters::problem_pill(
            id,
            problems.text,
            problems.detail.clone(),
            problems.detail,
            super::theme::severity_color(problems.severity, theme),
        )
        .into_any_element()
    }
}

impl NavPanel {
    /// The External Secrets entry's count: its four kinds together.
    fn external_secrets_problems(&self) -> Option<ProblemBadge> {
        let kinds = EsKind::ALL.map(EsKind::id);
        let badges = EsKind::ALL
            .into_iter()
            .zip(&kinds)
            .map(|(kind, id)| (kind.kind(), self.problems.get(id)));
        ProblemBadge::combined(badges)
    }

    /// What a collapsed `section`'s header says for the problems of the entries it hides.
    fn section_problems(&self, section: &NavSection) -> Option<ProblemBadge> {
        // No badges at all: nothing has been set for this cluster.
        if self.problems.is_empty() {
            return None;
        }
        let external = (section.title == CONFIG_AND_STORAGE && self.has_external_secrets())
            .then(|| self.external_secrets_problems());
        let badges = section
            .entries
            .iter()
            .filter(|entry| ProblemListKind::of(&entry.id).is_some())
            // The External Secrets entry counts these already.
            .filter(|entry| {
                external.is_none() || !EsKind::ALL.iter().any(|kind| kind.id() == entry.id)
            })
            .map(|entry| (entry.label.as_str(), self.problems.get(&entry.id)))
            .chain(
                external
                    .as_ref()
                    .map(|badge| (EXTERNAL_SECRETS_LABEL, badge.as_ref())),
            );
        ProblemBadge::combined(badges)
    }

    /// The list's scrollbar, to fill a column beside the panel.
    pub fn scrollbar(&self) -> impl IntoElement {
        div().absolute().inset_0().child(
            Scrollbar::vertical(&self.scroll)
                .id("nav-scrollbar")
                .mode(ScrollbarMode::Hover)
                // Over its own column, not over the list the handle belongs to.
                .viewport_from_layout(),
        )
    }

    pub fn new(cx: &mut Context<Self>) -> Self {
        NavPanel {
            focus: cx.focus_handle(),
            cursor: None,
            scroll_to_cursor: false,
            cluster: None,
            discovery: None,
            set: None,
            error: None,
            collapsed: HashMap::new(),
            set_peers: HashMap::new(),
            states: HashMap::new(),
            kinds_in_use: UseTracker::default(),
            member_use: HashMap::new(),
            member_states: HashMap::new(),
            folding: false,
            expanded_more: HashMap::new(),
            problems: HashMap::new(),
            selected: None,
            overview: false,
            external_secrets: false,
            external_secrets_open: false,
            set_external_secrets: false,
            scroll: ScrollHandle::new(),
            scroll_to_selected: false,
            connection_failed: false,
            waits_for_connect: false,
            connected: false,
            awaiting_confirmation: false,
        }
    }

    /// Shows `cluster`'s navigation (`None`: nothing is active).
    pub fn set_cluster(
        &mut self,
        cluster: Option<ClusterId>,
        discovery: Option<Arc<ClusterDiscovery>>,
        error: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.cluster != cluster {
            self.states.clear();
            self.problems.clear();
            self.selected = None;
            self.external_secrets = false;
            // The set's screen stays open as its active cluster changes.
            self.overview &= self.set.is_some();
            self.external_secrets_open &= self.set.is_some();
            self.cursor = None;
        }
        // A discovery refresh (a CRD added or changed) keeps what is known of the kinds that
        // stayed; only another cluster, or a discovery lost with its connection, starts over.
        let discovery_lost = self.discovery.is_some() && discovery.is_none();
        let tree_changed = self.cluster != cluster || !same_discovery(&self.discovery, &discovery);
        if self.cluster != cluster || discovery_lost {
            self.kinds_in_use.reset();
        }
        let changed = tree_changed || self.error != error;
        self.cluster = cluster;
        self.discovery = discovery;
        self.error = error;
        self.folding &= self.cluster.is_some() || self.set.is_some();
        if tree_changed {
            self.track_use(&[], &[]);
        }
        if changed {
            // A discovery that cannot vouch for the operator's group says nothing yet.
            self.external_secrets = match self.discovery.as_deref().map(external_secrets::detect) {
                Some(Detection::Served(_)) => true,
                Some(Detection::Unknown) => self.external_secrets,
                Some(Detection::NotServed) | None => false,
            };
            if !self.external_secrets && self.set.is_none() {
                self.external_secrets_open = false;
            }
            cx.notify();
        }
    }

    /// Forgets the open sections of clusters that are no longer listed, so contexts that come
    /// and go (cloud CLIs adding temporary ones, a KUBECONFIG switch) leave nothing behind.
    /// An open set with no active cluster keeps them under its first member, listed or not: that
    /// member may have left the kubeconfig while the set runs.
    pub fn retain_clusters(&mut self, listed: impl Fn(&str) -> bool) {
        let shown = match (&self.set, &self.cluster) {
            (Some(set), None) => set.first_member().cloned(),
            _ => None,
        };
        self.collapsed
            .retain(|cluster, _| listed(cluster) || shown.as_ref() == Some(cluster));
        self.expanded_more
            .retain(|cluster, _| listed(cluster) || shown.as_ref() == Some(cluster));
        self.set_peers.retain(|cluster, peers| {
            peers.retain(|peer| listed(peer));
            listed(cluster) || shown.as_ref() == Some(cluster)
        });
    }

    /// Forgets the toggles of sections that are gone (a CRD group uninstalled). A cluster's
    /// toggles are pruned only once its discovery arrived whole: nothing goes while it is
    /// loading, failed or partial. A cluster that shared a set may hold another member's
    /// sections, so its peers are asked too: a section one of them serves, or could not vouch
    /// for, stays, and nothing goes while a peer's discovery is missing or failed, or a set is
    /// open.
    pub(in crate::ui) fn retain_sections<'a>(
        &mut self,
        discovered: impl Fn(&str) -> Option<&'a Discovered>,
    ) {
        if self.set.is_some() {
            return;
        }
        for (cluster, collapsed) in &mut self.collapsed {
            let Some(own) = discovered(cluster) else {
                continue;
            };
            let Some(found) = &own.discovery else {
                continue;
            };
            if own.error.is_some() || !found.incomplete_groups.is_empty() {
                continue;
            }
            let peers: Option<Vec<_>> = self
                .set_peers
                .get(cluster)
                .into_iter()
                .flatten()
                .map(|peer| {
                    // A failed refresh keeps the discovery from before it.
                    let found = discovered(peer).filter(|found| found.error.is_none())?;
                    found.discovery.as_ref()
                })
                .collect();
            let Some(peers) = peers else {
                continue;
            };
            // An API group's section is titled by the group's name.
            collapsed.0.retain(|title, _| {
                std::iter::once(found)
                    .chain(peers.iter().copied())
                    .any(|d| {
                        d.navigation.sections.iter().any(|s| s.title == *title)
                            || d.incomplete_groups.contains(title)
                    })
            });
        }
    }

    /// The sections of `cluster` whose open or closed state is remembered, for tests.
    #[cfg(test)]
    pub(in crate::ui) fn remembered_sections(&self, cluster: &str) -> Vec<&str> {
        let mut titles: Vec<&str> = self
            .collapsed
            .get(cluster)
            .map(|c| c.0.keys().map(String::as_str).collect())
            .unwrap_or_default();
        titles.sort_unstable();
        titles
    }

    /// The watch state text of `id`'s row, for tests.
    #[cfg(test)]
    pub(in crate::ui) fn state_text_of(&self, id: &KindId) -> String {
        state_text(self.state_of(id))
    }

    /// Whether the row of `id` shows a denial, for tests.
    #[cfg(test)]
    pub(in crate::ui) fn denied(&self, id: &KindId) -> bool {
        self.folding && self.state_of(id).is_some_and(SyncState::is_no_access)
    }

    /// The clusters whose open sections are remembered, for tests.
    #[cfg(test)]
    pub(in crate::ui) fn remembered_clusters(&self) -> usize {
        self.collapsed.len()
    }

    /// Shows what the open set's `members` serve (`None`: no set is open), with `selected`
    /// marked: switching the active cluster inside a set keeps the set's kind open.
    pub fn set_cluster_set(
        &mut self,
        members: Option<Vec<MemberKinds>>,
        selected: Option<KindId>,
        cx: &mut Context<Self>,
    ) {
        match (members, &self.set) {
            (None, None) => {}
            (None, Some(_)) => {
                self.set = None;
                self.set_external_secrets = false;
                self.external_secrets_open = false;
                self.member_use.clear();
                self.member_states.clear();
                cx.notify();
            }
            (Some(members), Some(set)) if set.built_from(&members) => {}
            (Some(members), _) => {
                let names: BTreeSet<ClusterId> =
                    members.iter().map(|m| m.cluster.clone()).collect();
                for name in &names {
                    let peers = self.set_peers.entry(name.clone()).or_default();
                    peers.extend(names.iter().cloned());
                }
                let first = self.set.is_none();
                self.set = Some(SetKinds::new(members));
                if first {
                    self.member_use.clear();
                    self.member_states.clear();
                }
                cx.notify();
            }
        }
        if selected.is_some() && self.selected != selected {
            self.set_selected(selected, cx);
        }
    }

    /// Shows the problem counts of the cluster or set on screen.
    pub fn set_problem_badges(
        &mut self,
        badges: HashMap<KindId, ProblemBadge>,
        cx: &mut Context<Self>,
    ) {
        if self.problems != badges {
            self.problems = badges;
            cx.notify();
        }
    }

    /// The problem count shown beside `kind`, if any.
    #[cfg(test)]
    pub(in crate::ui) fn problem_badge(&self, kind: &KindId) -> Option<&ProblemBadge> {
        self.problems.get(kind)
    }

    /// The open set's kinds, if a set is open.
    pub(in crate::ui) fn set_kinds(&self) -> Option<&SetKinds> {
        self.set.as_ref()
    }

    /// What the tree shows, and the name its open sections are kept under.
    pub(in crate::ui) fn tree(&self) -> Option<(&ClusterId, &ClusterDiscovery)> {
        shown_tree(&self.set, &self.cluster, &self.discovery)
    }

    /// The name the tree keeps its sections and more rows under, even before its kinds arrive:
    /// the active cluster, else an open set's first member.
    pub(in crate::ui) fn tree_key(&self) -> Option<&ClusterId> {
        match &self.set {
            Some(set) => self.cluster.as_ref().or_else(|| set.first_member()),
            None => self.cluster.as_ref(),
        }
    }

    /// The more rows open under `cluster`, for tests.
    #[cfg(test)]
    pub(in crate::ui) fn expanded_more_of(&self, cluster: &str) -> BTreeSet<String> {
        self.expanded_more.get(cluster).cloned().unwrap_or_default()
    }

    pub fn set_connection_failed(&mut self, failed: bool, cx: &mut Context<Self>) {
        if self.connection_failed != failed {
            // The next connect starts over.
            if failed {
                self.kinds_in_use.reset();
            }
            self.connection_failed = failed;
            cx.notify();
        }
    }

    pub fn set_connected(
        &mut self,
        connected: bool,
        waits_for_connect: bool,
        cx: &mut Context<Self>,
    ) {
        if (self.connected, self.waits_for_connect) != (connected, waits_for_connect) {
            self.connected = connected;
            self.waits_for_connect = waits_for_connect;
            cx.notify();
        }
    }

    pub fn set_awaiting_confirmation(&mut self, waiting: bool, cx: &mut Context<Self>) {
        if self.awaiting_confirmation != waiting {
            self.awaiting_confirmation = waiting;
            cx.notify();
        }
    }
    pub fn set_states(
        &mut self,
        states: Vec<(KindId, SyncState)>,
        counts: Vec<(KindId, ObjectCount)>,
        cx: &mut Context<Self>,
    ) -> bool {
        let use_changed = self.track_use(&states, &counts);
        let states: HashMap<KindId, SyncState> = states.into_iter().collect();
        if states == self.states && !use_changed {
            return false;
        }
        self.states = states;
        cx.notify();
        true
    }

    fn track_use(
        &mut self,
        states: &[(KindId, SyncState)],
        counts: &[(KindId, ObjectCount)],
    ) -> bool {
        if !self.folding || self.set.is_some() {
            return false;
        }
        self.discovery.as_ref().is_some_and(|discovery| {
            self.kinds_in_use.update(
                discovery
                    .navigation
                    .sections
                    .iter()
                    .flat_map(|s| &s.entries),
                states,
                counts,
            )
        })
    }

    /// What a set member's watches say, for the set's tree (a kind is in use if any member has
    /// an object). Returns whether a kind's use changed.
    pub fn set_member_states(
        &mut self,
        member: &str,
        states: &[(KindId, SyncState)],
        counts: &[(KindId, ObjectCount)],
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(set) = &self.set else {
            return false;
        };
        // Kept while the tree is not folded too: a refusal's reason shows either way.
        let member_states: HashMap<KindId, SyncState> = states.iter().cloned().collect();
        let states_changed = self.member_states.get(member) != Some(&member_states);
        if states_changed {
            self.member_states.insert(member.to_owned(), member_states);
        }
        let (true, Some(discovery)) = (self.folding, set.member_discovery(member)) else {
            if states_changed {
                cx.notify();
            }
            return false;
        };
        let changed = self
            .member_use
            .entry(member.to_owned())
            .or_insert_with(|| {
                // A member's watches may be older than its tracker.
                let mut tracker = UseTracker::default();
                tracker.reset();
                tracker
            })
            .update(
                discovery
                    .navigation
                    .sections
                    .iter()
                    .flat_map(|s| &s.entries),
                states,
                counts,
            );
        if changed || states_changed {
            cx.notify();
        }
        changed
    }

    /// The watch state a row shows for `id`. In a set, a kind is denied only when no member that
    /// serves it, or has it watched, can list it, so its denial shows then (also with no active cluster), and one
    /// member's refusal never dims a kind another lists.
    fn state_of(&self, id: &KindId) -> Option<&SyncState> {
        let Some(set) = &self.set else {
            return self.states.get(id);
        };
        let state_in = |m: &ClusterId| self.member_states.get(m).and_then(|s| s.get(id));
        let mut serving: Vec<Option<&SyncState>> =
            set.serving_members(id).into_iter().map(state_in).collect();
        // A member whose discovery can't vouch for the kind (a refresh that failed) may still
        // have it watched: a live watch there means someone can list it.
        let live = set
            .unconfirmed_members(id)
            .into_iter()
            .filter_map(state_in)
            .find(|s| !s.is_no_access());
        if live.is_some() && !serving.is_empty() {
            serving.push(live);
        }
        if serving.is_empty() {
            return self.states.get(id);
        }
        if serving
            .iter()
            .all(|s| s.is_some_and(SyncState::is_no_access))
        {
            return serving[0];
        }
        self.states
            .get(id)
            .filter(|s| !s.is_no_access())
            .or_else(|| serving.into_iter().flatten().find(|s| !s.is_no_access()))
    }

    /// Whether `kind` is in use: in the set, on any member that serves it.
    fn use_of(&self, kind: &KindId) -> KindUse {
        match &self.set {
            Some(set) => set.combined_use(kind, &self.member_use),
            None => self.kinds_in_use.get(kind),
        }
    }

    pub(super) fn folding(&self) -> bool {
        self.folding
    }

    /// Folds the tree (the active cluster in All mode, or a set whose members all are). Turning
    /// it on starts from nothing known: watches may have restarted while it was off.
    pub fn set_folding(&mut self, folding: bool, cx: &mut Context<Self>) {
        let folding = folding && (self.cluster.is_some() || self.set.is_some());
        if self.folding != folding {
            self.folding = folding;
            self.kinds_in_use.reset();
            self.member_use.clear();
            self.member_states.clear();
            self.track_use(&[], &[]);
            cx.notify();
        }
    }

    /// Loads the saved expansions when a cluster is shown.
    pub fn set_expanded_more(
        &mut self,
        cluster: &str,
        expanded: BTreeSet<String>,
        cx: &mut Context<Self>,
    ) {
        if expanded.is_empty() {
            if self.expanded_more.remove(cluster).is_none() {
                return;
            }
        } else {
            if self.expanded_more.get(cluster) == Some(&expanded) {
                return;
            }
            self.expanded_more.insert(cluster.to_owned(), expanded);
        }
        cx.notify();
    }

    /// Folds sections by kind usage. Kinds whose watch state is no-access are reported as
    /// [`KindUse::Unknown`] rather than [`KindUse::NotInUse`], so an inaccessible kind stays
    /// visible (with its no-access tooltip) instead of being folded into the "N empty" row.
    ///
    /// The open kind is kept out of its section's "N empty" row, except while that row is
    /// expanded: then it stays under the row, so opening an empty kind does not move it.
    fn folded<'a>(&self, sections: &'a [NavSection]) -> Folded<'a> {
        let cluster = self.tree().map(|(cluster, _)| cluster);
        let open = self.selected.as_ref().filter(|kind| {
            !cluster.is_some_and(|cluster| {
                sections
                    .iter()
                    .find(|section| section.entries.iter().any(|entry| &entry.id == *kind))
                    .is_some_and(|section| self.more_expanded(cluster, &section.title))
            })
        });
        fold::fold(sections, &|kind| self.fold_use(kind), open, self.folding)
    }

    /// How folding sees `kind`: as [`Self::use_of`], except that a no-access kind is unknown.
    fn fold_use(&self, kind: &KindId) -> KindUse {
        if self.state_of(kind).is_some_and(SyncState::is_no_access) {
            KindUse::Unknown
        } else {
            self.use_of(kind)
        }
    }

    /// Whether `kind` is known to have no objects while folding: such rows are drawn dimmed,
    /// wherever they show.
    fn is_empty_kind(&self, kind: &KindId) -> bool {
        self.folding && self.fold_use(kind) == KindUse::NotInUse
    }

    fn more_expanded(&self, cluster: &str, key: &str) -> bool {
        self.expanded_more
            .get(cluster)
            .is_some_and(|keys| keys.contains(key))
    }

    pub fn set_selected(&mut self, kind: Option<KindId>, cx: &mut Context<Self>) {
        if let (Some(kind), Some((cluster, discovery))) =
            (&kind, shown_tree(&self.set, &self.cluster, &self.discovery))
        {
            self.collapsed
                .entry(cluster.clone())
                .or_default()
                .reveal(&discovery.navigation.sections, kind);
        }
        self.scroll_to_selected = self.selected != kind;
        // The cursor follows the open kind, however it was opened.
        if let Some(kind) = &kind {
            self.cursor = Some(NavRow::Kind(kind.clone()));
            self.overview = false;
            self.external_secrets_open = false;
        }
        self.selected = kind;
        cx.notify();
    }

    /// Marks the cluster overview as open or closed in the main area.
    pub fn set_overview(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.overview == open {
            return;
        }
        self.overview = open;
        if open {
            self.selected = None;
            self.external_secrets_open = false;
        }
        cx.notify();
    }

    /// Marks the External Secrets screen as open or closed in the main area.
    pub fn set_external_secrets_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.external_secrets_open == open {
            return;
        }
        self.external_secrets_open = open;
        if open {
            self.selected = None;
            self.overview = false;
            self.cursor = Some(NavRow::ExternalSecrets);
            self.scroll_to_selected = true;
            // Opened from elsewhere (an alert, the palette): its section shows it.
            if let Some((cluster, _)) = self.tree() {
                let cluster = cluster.clone();
                self.collapsed
                    .entry(cluster)
                    .or_default()
                    .open_titled(CONFIG_AND_STORAGE);
            }
        }
        cx.notify();
    }

    /// Whether the navigation has the External Secrets entry: the active cluster serves the
    /// operator's kinds, or, with a set open, some member does.
    pub fn has_external_secrets(&self) -> bool {
        if self.set.is_some() {
            self.set_external_secrets
        } else {
            self.external_secrets && self.cluster.is_some()
        }
    }

    /// Whether some member of the open set serves the operator's kinds.
    pub fn set_set_external_secrets(&mut self, served: bool, cx: &mut Context<Self>) {
        if self.set_external_secrets == served {
            return;
        }
        self.set_external_secrets = served;
        if !served {
            self.external_secrets_open = false;
        }
        cx.notify();
    }

    /// Whether the overview is marked as open.
    #[cfg(test)]
    pub fn overview_open(&self) -> bool {
        self.overview
    }

    /// The selected kind, if any.
    #[cfg(test)]
    pub fn selected(&self) -> Option<&KindId> {
        self.selected.as_ref()
    }

    /// The navigation's own focus: Tab cycles to it, and its keys work while it has it.
    pub fn focus_handle(&self) -> &FocusHandle {
        &self.focus
    }

    /// The rows the cursor can be on, top to bottom. Kinds discovery cannot list are skipped.
    pub(in crate::ui) fn rows(&self) -> Vec<NavRow> {
        let Some((cluster, discovery)) = self.tree() else {
            return Vec::new();
        };
        self.tree_rows(cluster, &discovery.navigation.sections)
            .iter()
            .filter(|row| !matches!(row, TreeRow::Kind(entry) if !entry.listable))
            .map(TreeRow::nav_row)
            .collect()
    }

    fn tree_rows<'a>(&self, cluster: &str, sections: &'a [NavSection]) -> Vec<TreeRow<'a>> {
        let folded = self.folded(sections);
        let default = Collapsed::default();
        let collapsed = self.collapsed.get(cluster).unwrap_or(&default);
        let mut rows = Vec::new();
        for section in folded.sections {
            self.push_section_rows(&mut rows, cluster, collapsed, section);
        }
        if !folded.empty_groups.is_empty() {
            let expanded = self.more_expanded(cluster, EMPTY_GROUPS_KEY);
            rows.push(TreeRow::More {
                key: EMPTY_GROUPS_KEY,
                count: folded.empty_groups.len(),
                expanded,
            });
            if expanded {
                for section in folded.empty_groups {
                    let group = FoldedSection::plain(section, &|kind| self.use_of(kind));
                    self.push_section_rows(&mut rows, cluster, collapsed, group);
                }
            }
        }
        rows
    }

    fn push_section_rows<'a>(
        &self,
        rows: &mut Vec<TreeRow<'a>>,
        cluster: &str,
        collapsed: &Collapsed,
        folded: FoldedSection<'a>,
    ) {
        let section = folded.section;
        let collapsed = collapsed.is_collapsed(section);
        rows.push(TreeRow::Section {
            section,
            collapsed,
            count: folded.count
                + usize::from(section.title == CONFIG_AND_STORAGE && self.has_external_secrets()),
        });
        if collapsed {
            return;
        }
        rows.extend(folded.shown.iter().copied().map(TreeRow::Kind));
        if section.title == CONFIG_AND_STORAGE && self.has_external_secrets() {
            rows.push(TreeRow::ExternalSecrets);
        }
        // The empty kinds open below their row, so the row stays where it was clicked.
        if !folded.hidden.is_empty() {
            let expanded = self.more_expanded(cluster, &section.title);
            rows.push(TreeRow::More {
                key: &section.title,
                count: folded.hidden.len(),
                expanded,
            });
            if expanded {
                rows.extend(folded.hidden.iter().copied().map(TreeRow::Kind));
            }
        }
    }

    /// Where the cursor is: where the arrows left it while that row shows, else on the open
    /// kind, else on the first row.
    pub(in crate::ui) fn cursor(&self) -> Option<NavRow> {
        let rows = self.rows();
        self.cursor
            .clone()
            .filter(|c| rows.contains(c))
            .or_else(|| {
                self.selected
                    .clone()
                    .map(NavRow::Kind)
                    .or(self
                        .external_secrets_open
                        .then_some(NavRow::ExternalSecrets))
                    .filter(|c| rows.contains(c))
            })
            .or_else(|| rows.first().cloned())
    }

    /// The overview's row. The arrows move over sections and kinds; from the keyboard, the
    /// overview opens through the command palette.
    fn render_overview(&self, theme: &Theme) -> impl IntoElement {
        h_flex()
            .id("nav-overview")
            .role(gpui_kit::accesskit::Role::Button)
            .aria_label("Overview")
            .flex_none()
            .px_2()
            .h(crate::ui::text_size::at_base(ROW_HEIGHT))
            .rounded(theme.radius)
            .text_sm()
            .cursor_pointer()
            .relative()
            .when(self.overview, |el| {
                el.bg(theme.list_active).child(super::theme::selection_edge(
                    theme.list_active_border,
                    px(4.),
                ))
            })
            .when(!self.overview, |el| el.hover(|el| el.bg(theme.list_hover)))
            .border_1()
            .border_color(super::theme::cursor_ring(theme, false))
            .on_click(registry::on_click(OpenClusterOverview))
            .child("Overview")
            .test_support()
    }

    /// The External Secrets entry, drawn like a kind's.
    fn render_external_secrets(&self, theme: &Theme, cursor: bool) -> AnyElement {
        let problems = self.external_secrets_problems();
        let open = self.external_secrets_open;
        h_flex()
            .id("nav-external-secrets")
            .role(gpui_kit::accesskit::Role::Button)
            .aria_label(EXTERNAL_SECRETS_LABEL)
            .pl_5()
            .pr_2()
            .h(crate::ui::text_size::at_base(ROW_HEIGHT))
            .flex_none()
            .gap_1()
            .rounded(theme.radius)
            .text_sm()
            .cursor_pointer()
            .on_click(registry::on_click(OpenExternalSecrets))
            .relative()
            .when(open, |el| {
                el.bg(theme.list_active).child(super::theme::selection_edge(
                    theme.list_active_border,
                    px(4.),
                ))
            })
            .when(!open, |el| el.hover(|el| el.bg(theme.list_hover)))
            .border_1()
            .border_color(super::theme::cursor_ring(theme, cursor))
            .child(
                div()
                    .id("nav-label-external-secrets")
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(EXTERNAL_SECRETS_LABEL)
                    .test_support(),
            )
            .children(problems.map(|problems| {
                problem_mark("nav-problems-external-secrets".to_owned(), problems, theme)
            }))
            .test_support()
            .into_any_element()
    }

    fn render_section(
        &self,
        section: &NavSection,
        index: usize,
        collapsed: bool,
        count: usize,
        theme: &Theme,
        cursor: bool,
    ) -> AnyElement {
        let problems = collapsed.then(|| self.section_problems(section)).flatten();
        let label = match &problems {
            Some(problems) => format!("{}, {}", section.title, problems.detail),
            None => section.title.clone(),
        };
        h_flex()
            .id(("nav-section", index))
            .flex_none()
            .aria_label(label)
            .px_1()
            .h(crate::ui::text_size::at_base(ROW_HEIGHT))
            .gap_1()
            .rounded(theme.radius)
            .cursor_pointer()
            .text_xs()
            .text_color(theme.muted_foreground)
            .hover(|el| el.bg(theme.list_hover))
            .border_1()
            .border_color(super::theme::cursor_ring(theme, cursor))
            .child(
                Icon::new(if collapsed {
                    IconName::ChevronRight
                } else {
                    IconName::ChevronDown
                })
                .xsmall(),
            )
            .child(
                div()
                    .id(("nav-section-label", index))
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(if section.kind == SectionKind::ApiGroup {
                        section.title.clone()
                    } else {
                        section.title.to_uppercase()
                    })
                    .tooltip({
                        let full = section.title.clone();
                        move |window, cx| Tooltip::new(full.clone()).build(window, cx)
                    })
                    .test_support(),
            )
            .children(problems.map(|problems| {
                problem_mark(format!("nav-section-problems-{index}"), problems, theme)
            }))
            .when(collapsed, |el| el.child(section_total(index, count, theme)))
            .on_click(registry::on_click(ToggleNavSection {
                section: section.title.clone(),
                ..Default::default()
            }))
            .test_support()
            .into_any_element()
    }

    fn render_more(
        &self,
        key: &str,
        count: usize,
        expanded: bool,
        theme: &Theme,
        cursor: bool,
    ) -> AnyElement {
        let (id, label) = if key == EMPTY_GROUPS_KEY {
            ("nav-empty-groups".to_owned(), empty_groups_label(count))
        } else {
            (format!("nav-more-{key}"), more_label(count))
        };
        let chevron_id = format!("{id}-chevron");
        h_flex()
            .id(SharedString::from(id))
            .role(gpui_kit::accesskit::Role::Button)
            .aria_label(label.clone())
            .when(key == EMPTY_GROUPS_KEY, |el| el.px_1())
            .when(key != EMPTY_GROUPS_KEY, |el| el.pl_5().pr_2())
            .h(crate::ui::text_size::at_base(ROW_HEIGHT))
            .flex_none()
            .gap_1()
            .rounded(theme.radius)
            .text_sm()
            .text_color(theme.muted_foreground)
            .cursor_pointer()
            .hover(|el| el.bg(theme.list_hover))
            .border_1()
            .border_color(super::theme::cursor_ring(theme, cursor))
            .on_click(registry::on_click(ToggleNavSection {
                section: key.to_owned(),
                more: true,
            }))
            .child(
                h_flex()
                    .id(SharedString::from(chevron_id))
                    .flex_none()
                    .aria_label(if expanded { "expanded" } else { "collapsed" })
                    .child(Icon::new(more_chevron(expanded)).xsmall())
                    .test_support(),
            )
            .child(label)
            .test_support()
            .into_any_element()
    }

    fn entry_marker(&self, id: &KindId) -> Option<Marker> {
        let state = self.state_of(id)?;
        if self.folding && state.is_no_access() {
            Some(Marker::Failed)
        } else {
            marker(state)
        }
    }

    fn render_entry(&self, entry: &NavEntry, theme: &Theme, cursor: bool) -> impl IntoElement {
        let is_selected = self.selected.as_ref() == Some(&entry.id);
        let state = self.state_of(&entry.id);
        let mark = self.entry_marker(&entry.id);
        let state_text = state_text(state);
        let listable = entry.listable;
        let no_access = state.is_some_and(SyncState::is_no_access);
        let denied = self.folding && no_access;
        let label = match mark {
            _ if !listable || no_access => format!("{}, cannot be listed", entry.label),
            Some(Marker::Loading) => format!("{}, loading", entry.label),
            Some(Marker::Reconnecting) => format!("{}, reconnecting", entry.label),
            Some(Marker::Failed) => format!("{}, failed", entry.label),
            None => entry.label.clone(),
        };
        let empty = self.is_empty_kind(&entry.id);
        let coverage = self.set.as_ref().and_then(|s| s.coverage(&entry.id));
        let badge = coverage.and_then(|c| c.badge().map(|text| (text, c.detail())));
        let tip = format!(
            "{}\n{} {}{}\n{}{}",
            entry.label,
            entry.api_version,
            entry.kind,
            if entry.namespaced {
                ""
            } else {
                " (cluster-scoped)"
            },
            if denied {
                format!("cannot be listed\n{state_text}")
            } else if listable {
                state_text
            } else {
                "cannot be listed".to_owned()
            },
            badge
                .as_ref()
                .map_or_else(String::new, |(_, detail)| format!("\n{detail}")),
        );
        let problems = self.problems.get(&entry.id).cloned();
        let tip = match &problems {
            Some(problems) => format!("{tip}\n{}", problems.detail),
            None => tip,
        };
        let open = entry.id.to_string();
        let row_bounds = Rc::new(Cell::new(Bounds::<Pixels>::default()));
        h_flex()
            .id(SharedString::from(format!("nav-{}", entry.id)))
            .role(gpui_kit::accesskit::Role::Button)
            .aria_label(label)
            .pl_5()
            .pr_2()
            .h(crate::ui::text_size::at_base(ROW_HEIGHT))
            // Rows keep their height in the scrolling column instead of shrinking to fit it.
            .flex_none()
            .gap_1()
            .rounded(theme.radius)
            .text_sm()
            .when(!listable || denied || empty, |el| {
                el.text_color(theme.muted_foreground)
            })
            .when(listable, |el| {
                el.cursor_pointer().on_click(registry::on_click(OpenView {
                    kind: open,
                    ..Default::default()
                }))
            })
            // The open kind is marked with the accent, as selections are.
            .relative()
            .when(is_selected, |el| {
                el.bg(theme.list_active).child(super::theme::selection_edge(
                    theme.list_active_border,
                    px(4.),
                ))
            })
            .when(!is_selected && listable, |el| {
                el.hover(|el| el.bg(theme.list_hover))
            })
            // The keyboard cursor, while the navigation has focus.
            // Every row has the border, so the ring moving shifts nothing.
            .border_1()
            .border_color(super::theme::cursor_ring(theme, cursor))
            .child(
                div()
                    .id(SharedString::from(format!("nav-label-{}", entry.id)))
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(entry.label.clone())
                    .test_support(),
            )
            .children(badge.map(|(badge, detail)| {
                plain_badge(
                    SharedString::from(format!("nav-coverage-{}", entry.id)).into(),
                    badge,
                    detail,
                    theme,
                )
            }))
            .children(problems.map(|problems| {
                problem_mark(format!("nav-problems-{}", entry.id), problems, theme)
            }))
            .children(mark.map(|m| match m {
                // Static, not a spinner: dozens of kinds load at once after activation, and
                // animating them all would keep the window redrawing.
                Marker::Loading => ring(theme.muted_foreground),
                Marker::Reconnecting => dot(theme.warning),
                Marker::Failed => dot(theme.danger),
            }))
            // Beside the row, not under the pointer, where it would cover the rows below.
            .child({
                let bounds = row_bounds.clone();
                canvas(move |b, _, _| bounds.set(b), |_, _, _, _| {})
                    .absolute()
                    .size_full()
            })
            .tooltip(move |window, cx| {
                beside_row(
                    Tooltip::new(tip.clone()),
                    row_bounds.get(),
                    window.mouse_position(),
                )
                .build(window, cx)
            })
            .test_support()
    }
}

/// The open set's kinds, none until a member has reported some, else the active cluster's. Takes
/// the fields, so a caller can change the panel's other fields while holding the result.
fn shown_tree<'a>(
    set: &'a Option<SetKinds>,
    cluster: &'a Option<ClusterId>,
    discovery: &'a Option<Arc<ClusterDiscovery>>,
) -> Option<(&'a ClusterId, &'a ClusterDiscovery)> {
    if let Some(set) = set {
        if !set.has_kinds() {
            return None;
        }
        let key = cluster.as_ref().or_else(|| set.first_member())?;
        return Some((key, set.discovery()));
    }
    Some((cluster.as_ref()?, discovery.as_deref()?))
}

/// The label of the row that stands for the folded empty groups.
fn empty_groups_label(count: usize) -> String {
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} empty group{plural}")
}

/// The label of the row that stands for a section's folded empty kinds.
fn more_label(count: usize) -> String {
    format!("{count} empty")
}

/// The chevron of a more row, pointing down when expanded and right when collapsed like section
/// headers.
fn more_chevron(expanded: bool) -> IconName {
    if expanded {
        IconName::ChevronDown
    } else {
        IconName::ChevronRight
    }
}

fn same_discovery(a: &Option<Arc<ClusterDiscovery>>, b: &Option<Arc<ClusterDiscovery>>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        _ => false,
    }
}

fn ring(color: Hsla) -> AnyElement {
    status_dot(color, false)
        .mx_1()
        .flex_none()
        .into_any_element()
}

fn dot(color: Hsla) -> AnyElement {
    status_dot(color, true)
        .mx_1()
        .flex_none()
        .into_any_element()
}

impl Render for NavPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let mut rows: Vec<AnyElement> = Vec::new();
        let mut selected_row = None;
        let mut cursor_row = None;
        let focused = self.focus.is_focused(window);
        let cursor = if focused { self.cursor() } else { None };
        match (self.tree(), self.cluster.is_some() || self.set.is_some()) {
            (None, false) => {}
            (None, true) => {
                // A failed connection has its Retry in the main area; only a failed discovery
                // (with a connection) offers one here.
                // An open set's kinds are still coming; the active cluster's state is not theirs.
                let own = self.set.is_none();
                let retry = own
                    && !self.connection_failed
                    && !self.awaiting_confirmation
                    && self.error.is_some();
                let status = if own && self.awaiting_confirmation {
                    "Waiting for kubeconfig to be confirmed."
                } else if own && self.waits_for_connect {
                    "Not connected."
                } else if own && self.connection_failed {
                    "Connection failed."
                } else if own && self.error.is_some() {
                    "Discovery failed. Flint retries on its own."
                } else if own && !self.connected {
                    "Connecting…"
                } else {
                    "Discovering resources…"
                };
                rows.push(
                    v_flex()
                        .id("nav-status")
                        .aria_label(status)
                        .flex_none()
                        .px_2()
                        .gap_2()
                        .items_start()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(status)
                        .when(retry, |el| {
                            el.child(super::theme::retry_button("nav-retry", RetryConnection))
                        })
                        .test_support()
                        .into_any_element(),
                );
            }
            (Some((cluster, discovery)), _) => {
                let sections = &discovery.navigation.sections;
                let section_indices: HashMap<_, _> = sections
                    .iter()
                    .enumerate()
                    .map(|(i, section)| (section.title.as_str(), i))
                    .collect();
                let mut first_group = true;
                let mut in_empty_groups = false;
                if self.cluster.is_some() {
                    rows.push(self.render_overview(&theme).into_any_element());
                }
                for row in self.tree_rows(cluster, sections) {
                    let ring = cursor.as_ref().is_some_and(|c| *c == row.nav_row());
                    let element = match row {
                        TreeRow::Section {
                            section,
                            collapsed,
                            count,
                        } => {
                            if section.kind == SectionKind::ApiGroup
                                && first_group
                                && !in_empty_groups
                            {
                                first_group = false;
                                rows.push(
                                    div()
                                        .id("nav-custom-resources")
                                        .flex_none()
                                        .px_2()
                                        .pt_3()
                                        .pb_1()
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(theme.muted_foreground)
                                        .child("CUSTOM RESOURCES")
                                        .into_any_element(),
                                );
                            }
                            if section.kind == SectionKind::Other && !first_group {
                                rows.push(div().flex_none().h(px(8.)).into_any_element());
                            }
                            let index = section_indices[section.title.as_str()];
                            self.render_section(section, index, collapsed, count, &theme, ring)
                        }
                        TreeRow::Kind(entry) => {
                            if self.selected.as_ref() == Some(&entry.id) {
                                selected_row = Some(rows.len());
                            }
                            self.render_entry(entry, &theme, ring).into_any_element()
                        }
                        TreeRow::More {
                            key,
                            count,
                            expanded,
                        } => {
                            in_empty_groups |= key == EMPTY_GROUPS_KEY;
                            self.render_more(key, count, expanded, &theme, ring)
                        }
                        TreeRow::ExternalSecrets => {
                            if self.external_secrets_open {
                                selected_row = Some(rows.len());
                            }
                            self.render_external_secrets(&theme, ring)
                        }
                    };
                    if ring {
                        cursor_row = Some(rows.len());
                    }
                    rows.push(element);
                }
            }
        }
        if let Some(error) = &self.error {
            let full = error.clone();
            rows.push(
                (div()
                    .id("discovery-error")
                    .flex_none()
                    .px_2()
                    .pt_2()
                    .text_xs()
                    .text_color(theme.danger)
                    .truncate()
                    .child(format!("Discovery: {error}"))
                    .tooltip(move |window, cx| Tooltip::new(full.clone()).build(window, cx)))
                .into_any_element(),
            );
        }
        // Bring the open kind into view once, after it was opened from outside the navigation
        // (FLINT_VIEW, or switching back to a cluster).
        if let Some(ix) = selected_row.filter(|_| self.scroll_to_selected) {
            self.scroll_to_selected = false;
            self.scroll.scroll_to_item(ix);
        }
        // And the cursor's, once the arrows moved it.
        if let Some(ix) = cursor_row.filter(|_| self.scroll_to_cursor) {
            self.scroll_to_cursor = false;
            self.scroll.scroll_to_item(ix);
        }
        v_flex()
            .id("nav")
            .key_context(registry::NAVIGATION)
            .track_focus(&self.focus)
            .map(|el| Self::register_actions(el, cx))
            .track_scroll(&self.scroll)
            .size_full()
            .overflow_y_scroll()
            .gap_px()
            .px_1p5()
            .py_1()
            .children(rows)
            .test_support()
    }
}

#[path = "nav_actions.rs"]
mod actions;

#[cfg(any(test, feature = "automation"))]
#[path = "nav_state.rs"]
mod state;

#[cfg(test)]
mod tests {
    #[test]
    fn collapsed_totals_name_the_kinds_and_stay_muted() {
        use gpui_kit::Styled as _;
        let theme = crate::ui::theme::tests::resolved(
            crate::ui::theme::themes(&crate::ui::accent::CANDIDATES[0]).0,
        );
        assert_eq!(super::kind_count_label(1), "1 kind");
        assert_eq!(super::kind_count_label(5), "5 kinds");
        let mut total = super::section_total(0, 5, &theme);
        assert_eq!(total.text_style().color, Some(theme.muted_foreground));
    }

    #[test]
    fn one_empty_group_is_not_plural() {
        assert_eq!(super::empty_groups_label(1), "1 empty group");
        assert_eq!(super::empty_groups_label(2), "2 empty groups");
    }

    #[test]
    fn more_label_counts_empty_kinds() {
        assert_eq!(super::more_label(2), "2 empty");
        assert_eq!(super::more_label(5), "5 empty");
    }

    use super::{Collapsed, Marker, collapsed_by_default, marker, state_text};
    use flint_core::{KindId, NavEntry, NavSection, RefusalCause, SectionKind, SyncState};

    fn section(title: &str, kind: SectionKind, plural: &str) -> NavSection {
        NavSection {
            title: title.into(),
            kind,
            entries: vec![NavEntry {
                id: KindId::new(
                    if kind == SectionKind::ApiGroup {
                        title
                    } else {
                        ""
                    },
                    plural,
                ),
                label: plural.into(),
                kind: plural.into(),
                singular: String::new(),
                short_names: Vec::new(),
                api_version: "v1".into(),
                namespaced: true,
                listable: true,
                watchable: true,
            }],
        }
    }

    // covers UP-22
    #[test]
    fn only_workloads_start_open_and_sections_toggle() {
        let workloads = section("Workloads", SectionKind::BuiltIn, "pods");
        let group = section("example.com", SectionKind::ApiGroup, "widgets");
        assert!(!collapsed_by_default(&workloads));
        assert!(collapsed_by_default(&group));
        assert!(collapsed_by_default(&section(
            "Network",
            SectionKind::BuiltIn,
            "services"
        )));
        assert!(collapsed_by_default(&section(
            "Other",
            SectionKind::Other,
            "bindings"
        )));

        let mut collapsed = Collapsed::default();
        assert!(collapsed.is_collapsed(&group));
        collapsed.toggle(&group);
        assert!(!collapsed.is_collapsed(&group));
        collapsed.toggle(&workloads);
        assert!(collapsed.is_collapsed(&workloads));
    }

    // covers UP-22
    #[test]
    fn opening_a_crd_list_reveals_its_group() {
        let sections = vec![
            section("Workloads", SectionKind::BuiltIn, "pods"),
            section("example.com", SectionKind::ApiGroup, "widgets"),
        ];
        let mut collapsed = Collapsed::default();
        collapsed.reveal(&sections, &KindId::new("example.com", "widgets"));
        assert!(!collapsed.is_collapsed(&sections[1]));
        assert!(!collapsed.is_collapsed(&sections[0]));
    }

    // covers UP-27
    #[test]
    fn only_unhealthy_or_loading_kinds_get_a_marker() {
        assert_eq!(marker(&SyncState::Synced), None);
        assert_eq!(marker(&SyncState::Idle), None);
        assert_eq!(marker(&SyncState::Loading), Some(Marker::Loading));
        assert_eq!(
            marker(&SyncState::Reconnecting { error: None }),
            Some(Marker::Reconnecting)
        );
        assert_eq!(
            marker(&SyncState::Failed {
                error: "gone".into(),
                cause: Some(RefusalCause::NotFound),
            }),
            Some(Marker::Failed)
        );
    }

    // covers UP-27
    #[test]
    fn a_denied_kind_is_calm_and_a_missing_one_is_not_called_denied() {
        let refused = |retrying: bool, cause| {
            let error = "refused".to_owned();
            if retrying {
                SyncState::RetryingRefusal { error, cause }
            } else {
                SyncState::Failed { error, cause }
            }
        };
        let denied = Some(RefusalCause::Denied);
        let missing = Some(RefusalCause::NotFound);
        assert_eq!(marker(&refused(true, denied)), Some(Marker::Loading));
        assert_eq!(marker(&refused(false, denied)), None);
        assert_eq!(marker(&refused(true, missing)), Some(Marker::Reconnecting));
        assert_eq!(marker(&refused(false, None)), Some(Marker::Failed));
        let text = |state: SyncState| state_text(Some(&state));
        assert_eq!(text(refused(true, denied)), "checking access: refused");
        assert_eq!(text(refused(false, denied)), "no access: refused");
        assert_eq!(text(refused(true, missing)), "reconnecting: refused");
        assert_eq!(text(refused(false, missing)), "failed: refused");
        assert_eq!(text(refused(false, None)), "failed: refused");
    }
}
