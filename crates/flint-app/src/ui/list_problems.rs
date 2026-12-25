//! The "Problems" toggle of a list and the problem counts in the navigation (#273).
//!
//! What counts as a problem comes from the cluster's telemetry feed, which classifies typed
//! objects with [`flint_core::problems::Classifier`]. This module only reads a finished
//! [`TelemetrySnapshot`], so it adds no LIST or watch.
//!
//! A row is hidden only when its kind was checked on its cluster, the feed has judged that exact
//! object, and it is not a problem. A kind that could not be checked keeps its rows and says so,
//! and its count is never zero. A row newer than the feed, such as a recreated pod, stays too.
//!
//! Matching a row is one hash lookup, on the background job that already filters the list.

// module-tests: list_problems_tests.rs

use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::HashMap;
use std::sync::Arc;

use flint_core::external_secrets::EsKind;
use flint_core::problem_objects::{KindTally, ObjectKind, ProblemObject};
use flint_core::problems::{ProblemSeverity, Scaler};
use flint_core::telemetry::{
    Availability, CheckedObjects, KindCheck, TelemetrySnapshot, WatchedKind,
};
use flint_core::{ClusterId, ColumnRole, KindId, Row};
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::Theme;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{IconName, Selectable as _, Sizable as _, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::CountedObjects;
use crate::ui::dashboard::overview::described;
use crate::ui::dashboard::{cluster_unread, kind_unread};
use crate::ui::list_model::{CHAR_WIDTH, MARKER_CHARS};
use crate::ui::text_size::at_base;

/// The element id of the banner saying a kind could not be checked.
pub const UNCHECKED_BANNER: &str = "list-problems-unchecked";

/// What the marker of a row says that is shown only because the feed has not judged it yet.
pub(in crate::ui) const UNJUDGED: &str = "Not checked for problems yet";

/// The marker of such a row, after its name. `id` tells the row from any other of the list.
pub(super) fn unjudged_marker(id: &str, theme: &Theme) -> AnyElement {
    let tip = SharedString::new_static(UNJUDGED);
    crate::ui::held::tag(format!("unjudged-{id}"), "New", tip, theme)
}

/// What that marker takes from the cell of `role`. It is gone with the next check, so the
/// column is not widened for it.
pub(super) fn unjudged_room(unjudged: bool, role: ColumnRole) -> f32 {
    if unjudged && role == ColumnRole::Name {
        MARKER_CHARS as f32 * CHAR_WIDTH
    } else {
        0.
    }
}

/// What a row says whose kind was not checked on its cluster, among others that were.
pub(super) const NOT_CHECKED: &str = "Not checked for problems";

/// What a row says that was listed for a problem it no longer has.
const NO_LONGER: &str = "No problem found now";

/// What a row says that fails only because of the External Secrets problem it is grouped under.
const GROUPED: &str = "Fails because of a problem with its store or its ClusterExternalSecret";

/// How tall the line under a row is that says why it is shown.
const REASON_HEIGHT: f32 = 18.;

/// How tall a list's rows are, with or without a line under each that says why it is shown.
pub(super) fn row_height(says_why: bool) -> f32 {
    super::ROW_HEIGHT + if says_why { REASON_HEIGHT } else { 0. }
}

/// A row, `el`, of its `cells`, with `reason` on a line of its own under them.
pub(super) fn row_lines(
    el: Stateful<Div>,
    cells: [AnyElement; 3],
    reason: Option<AnyElement>,
) -> Stateful<Div> {
    let Some(reason) = reason else {
        return el.children(cells).child(div().flex_1());
    };
    let line = h_flex()
        .w_full()
        .h(at_base(super::ROW_HEIGHT))
        .flex_none()
        .children(cells)
        .child(div().flex_1());
    el.flex_col().items_start().child(line).child(reason)
}

/// The line under a row that says why it is shown, kept in view while `scroll` moves the cells.
/// `width` is the pane's: what does not fit is cut, and whole in its tooltip and, for the
/// selected row, under the list ([`reason_note`]).
pub(super) fn reason_line(
    id: &str,
    reason: SharedString,
    width: Option<f32>,
    scroll: &ScrollHandle,
    theme: &Theme,
) -> AnyElement {
    let line = div()
        .id(SharedString::from(format!("reason-{id}")))
        .h(at_base(REASON_HEIGHT))
        .when_some(width, |el, width| el.w(at_base(width)))
        .flex_none()
        .px_2()
        .text_xs()
        .text_color(theme.muted_foreground)
        .truncate()
        .aria_label(reason.clone())
        .child(reason.clone())
        .tooltip(super::list_tooltip(reason));
    super::pinned::keep(line.test_support(), scroll, false).into_any_element()
}

/// Under the rows: why the selected one, `name`, is shown, in full, so that a cut line can be
/// read from the keyboard.
pub(super) fn reason_note(name: &str, reason: &str, theme: &Theme) -> AnyElement {
    let text = SharedString::from(format!("{name}: {reason}"));
    // Not a notice, which cuts and scrolls a long text: only the mouse would reach the rest.
    div()
        .id("list-selected-reason")
        .flex_none()
        .px_3()
        .py_1()
        .text_xs()
        .text_color(theme.info)
        .bg(theme.info.opacity(0.08))
        .aria_label(text.clone())
        .child(text)
        .test_support()
        .into_any_element()
}

/// The notes that apply, as one.
pub(super) fn joined(notes: impl IntoIterator<Item = Option<String>>) -> Option<String> {
    let notes: Vec<String> = notes.into_iter().flatten().collect();
    (!notes.is_empty()).then(|| notes.join(" "))
}

/// Whether the toggle shows its icon alone. An unknown width (before the first layout) counts
/// as wide, so a wide list does not flash the compact toolbar.
pub(super) fn icon_only(pane_width: Option<f32>) -> bool {
    // At large text sizes even a 400 px pane has less than 360 px of unscaled
    // space. Keep the toggle at icon width in both states to leave room for the filter.
    pane_width.is_some_and(|width| width < 360.)
}

/// The icon of the icon-only toggle. The state shows in its shape, not by colour alone.
pub(super) fn icon_only_icon(on: bool) -> IconName {
    if on {
        IconName::Check
    } else {
        IconName::TriangleAlert
    }
}

/// The toolbar's toggle. The caller adds what a click does.
pub fn toggle_button(on: bool, pane_width: Option<f32>) -> Button {
    let icon_only = icon_only(pane_width);
    Button::new("toggle-problems")
        .xsmall()
        .outline()
        .when(icon_only, |button| {
            button
                .icon(icon_only_icon(on))
                .accessibility_label("Problems")
        })
        .when(!icon_only, |button| button.label("Problems"))
        .selected(on)
        .toggled(on)
        .when(on, |button| button.primary())
        .when(on && !icon_only, |button| button.icon(IconName::Check))
        .tooltip("Show only rows with problems")
}

/// A list kind the shared problem rules can judge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProblemListKind {
    Pods,
    Nodes,
    Jobs,
    Deployments,
    StatefulSets,
    DaemonSets,
    Hpas,
    ScaledObjects,
    NodePools,
    NodeClaims,
    ExternalSecrets,
    ClusterExternalSecrets,
    SecretStores,
    ClusterSecretStores,
    ArgoApplications,
    FluxKustomizations,
    FluxHelmReleases,
}

impl ProblemListKind {
    const ALL: [Self; 17] = [
        Self::Pods,
        Self::Nodes,
        Self::Jobs,
        Self::Deployments,
        Self::StatefulSets,
        Self::DaemonSets,
        Self::Hpas,
        Self::ScaledObjects,
        Self::NodePools,
        Self::NodeClaims,
        Self::ExternalSecrets,
        Self::ClusterExternalSecrets,
        Self::SecretStores,
        Self::ClusterSecretStores,
        Self::ArgoApplications,
        Self::FluxKustomizations,
        Self::FluxHelmReleases,
    ];

    const fn of_external_secrets(kind: EsKind) -> Self {
        match kind {
            EsKind::ExternalSecret => Self::ExternalSecrets,
            EsKind::ClusterExternalSecret => Self::ClusterExternalSecrets,
            EsKind::SecretStore => Self::SecretStores,
            EsKind::ClusterSecretStore => Self::ClusterSecretStores,
        }
    }

    /// The problem kind of a list, by exact API group: a CRD also named `pods` is not one.
    pub fn of(kind: &KindId) -> Option<Self> {
        match kind.as_str() {
            "pods" => Some(Self::Pods),
            "nodes" => Some(Self::Nodes),
            "jobs.batch" => Some(Self::Jobs),
            "deployments.apps" => Some(Self::Deployments),
            "statefulsets.apps" => Some(Self::StatefulSets),
            "daemonsets.apps" => Some(Self::DaemonSets),
            "horizontalpodautoscalers.autoscaling" => Some(Self::Hpas),
            "scaledobjects.keda.sh" => Some(Self::ScaledObjects),
            "nodepools.karpenter.sh" => Some(Self::NodePools),
            "nodeclaims.karpenter.sh" => Some(Self::NodeClaims),
            "applications.argoproj.io" => Some(Self::ArgoApplications),
            "kustomizations.kustomize.toolkit.fluxcd.io" => Some(Self::FluxKustomizations),
            "helmreleases.helm.toolkit.fluxcd.io" => Some(Self::FluxHelmReleases),
            _ => EsKind::ALL
                .into_iter()
                .find(|es| es.qualified_plural() == kind.as_str())
                .map(Self::of_external_secrets),
        }
    }

    fn kind_id(self) -> KindId {
        match self {
            Self::Pods => KindId::pods(),
            Self::Nodes => KindId::new("", "nodes"),
            Self::Jobs => KindId::new("batch", "jobs"),
            Self::Deployments => KindId::new("apps", "deployments"),
            Self::StatefulSets => KindId::new("apps", "statefulsets"),
            Self::DaemonSets => KindId::new("apps", "daemonsets"),
            Self::Hpas => KindId::new(Scaler::Hpa.group(), Scaler::Hpa.resource()),
            Self::ScaledObjects => KindId::new(Scaler::Keda.group(), Scaler::Keda.resource()),
            Self::NodePools => KindId::new(Scaler::NodePool.group(), Scaler::NodePool.resource()),
            Self::NodeClaims => {
                KindId::new(Scaler::NodeClaim.group(), Scaler::NodeClaim.resource())
            }
            Self::ExternalSecrets => EsKind::ExternalSecret.id(),
            Self::ClusterExternalSecrets => EsKind::ClusterExternalSecret.id(),
            Self::SecretStores => EsKind::SecretStore.id(),
            Self::ClusterSecretStores => EsKind::ClusterSecretStore.id(),
            Self::ArgoApplications => KindId::new("argoproj.io", "applications"),
            Self::FluxKustomizations => {
                KindId::new("kustomize.toolkit.fluxcd.io", "kustomizations")
            }
            Self::FluxHelmReleases => KindId::new("helm.toolkit.fluxcd.io", "helmreleases"),
        }
    }

    fn watched(self) -> WatchedKind {
        match self {
            Self::Pods => WatchedKind::Pods,
            Self::Nodes => WatchedKind::Nodes,
            Self::Jobs => WatchedKind::Jobs,
            Self::Deployments => WatchedKind::Deployments,
            Self::StatefulSets => WatchedKind::StatefulSets,
            Self::DaemonSets => WatchedKind::DaemonSets,
            Self::Hpas => WatchedKind::HorizontalPodAutoscalers,
            Self::ScaledObjects => WatchedKind::ScaledObjects,
            Self::NodePools => WatchedKind::NodePools,
            Self::NodeClaims => WatchedKind::NodeClaims,
            Self::ExternalSecrets => WatchedKind::ExternalSecrets,
            Self::ClusterExternalSecrets => WatchedKind::ClusterExternalSecrets,
            Self::SecretStores => WatchedKind::SecretStores,
            Self::ClusterSecretStores => WatchedKind::ClusterSecretStores,
            Self::ArgoApplications => WatchedKind::ArgoApplications,
            Self::FluxKustomizations => WatchedKind::FluxKustomizations,
            Self::FluxHelmReleases => WatchedKind::FluxHelmReleases,
        }
    }

    /// Whether `snapshot` read every kind this list's rows are judged from, so the toggle can
    /// hide the rows it judged healthy: a ScaledObject's problems are its own and its HPA's. An
    /// add-on's kind the cluster does not serve has none.
    fn read_in(self, snapshot: &TelemetrySnapshot) -> bool {
        let check = snapshot.kind(self.watched());
        if *check != KindCheck::Current {
            return check.known(self.watched());
        }
        self != Self::ScaledObjects
            || *snapshot.kind(WatchedKind::HorizontalPodAutoscalers) == KindCheck::Current
    }

    /// Why [`Self::read_in`] is false, naming the kind that could not be read: itself, or the HPAs
    /// a ScaledObject is judged with.
    fn unread_in(self, snapshot: &TelemetrySnapshot) -> Option<String> {
        let cause = |kind: WatchedKind| {
            let check = snapshot.kind(kind);
            if check.known(kind) {
                None
            } else {
                kind_unread(kind, check)
            }
        };
        cause(self.watched())
            .or_else(|| {
                (self == Self::ScaledObjects
                    && *snapshot.kind(self.watched()) == KindCheck::Current)
                    .then(|| cause(WatchedKind::HorizontalPodAutoscalers))
                    .flatten()
            })
            // Its last values are kept while the cluster cannot be reached.
            .or_else(|| cluster_unread(&snapshot.availability))
            .map(|why| why.trim_end_matches('.').to_owned())
    }

    /// Whether its objects live in namespaces, so a namespace choice narrows its count.
    const fn namespaced(self) -> bool {
        !matches!(
            self,
            Self::Nodes
                | Self::NodePools
                | Self::NodeClaims
                | Self::ClusterExternalSecrets
                | Self::ClusterSecretStores
        )
    }

    /// Core's kind of the same objects.
    const fn object_kind(self) -> ObjectKind {
        match self {
            Self::Pods => ObjectKind::Pods,
            Self::Nodes => ObjectKind::Nodes,
            Self::Jobs => ObjectKind::Jobs,
            Self::Deployments => ObjectKind::Deployments,
            Self::StatefulSets => ObjectKind::StatefulSets,
            Self::DaemonSets => ObjectKind::DaemonSets,
            Self::Hpas => ObjectKind::Hpas,
            Self::ScaledObjects => ObjectKind::ScaledObjects,
            Self::NodePools => ObjectKind::NodePools,
            Self::NodeClaims => ObjectKind::NodeClaims,
            Self::ExternalSecrets => ObjectKind::ExternalSecrets,
            Self::ClusterExternalSecrets => ObjectKind::ClusterExternalSecrets,
            Self::SecretStores => ObjectKind::SecretStores,
            Self::ClusterSecretStores => ObjectKind::ClusterSecretStores,
            Self::ArgoApplications => ObjectKind::ArgoApplications,
            Self::FluxKustomizations => ObjectKind::FluxKustomizations,
            Self::FluxHelmReleases => ObjectKind::FluxHelmReleases,
        }
    }
}

/// The problem objects of one kind on one cluster, and which objects the feed judged.
#[derive(Debug, Default, PartialEq, Eq)]
struct Findings {
    /// To match rows against.
    objects: CountedObjects,
    /// Core's count of the same objects, which the badges show. `None` while the count is
    /// unknown though the rows can be judged: an ExternalSecret whose target is not verified yet
    /// keeps its own row, and the rows judged healthy are still hidden.
    tally: Option<KindTally>,
    judged: Arc<CheckedObjects>,
    /// Why each of `objects` is one, as the overview says it, by [`object_key`].
    reasons: HashMap<String, SharedString>,
}

/// An object's UID, or its namespace and name where it reported none, as [`CountedObjects`]
/// matches it. A UID holds no `/`; a cluster-scoped name could only be one if it were its UID.
fn object_key(namespace: Option<&str>, name: &str, uid: Option<&str>) -> String {
    match uid.filter(|uid| !uid.is_empty()) {
        Some(uid) => uid.to_owned(),
        None => CountedObjects::key(namespace, name),
    }
}

/// One problem as the overview says it, with how bad it is.
type Said = (ProblemSeverity, Cow<'static, str>);

/// Why each object with a counted problem in `snapshot` has one, by kind: its problems, the worst
/// first, each once.
fn reasons(snapshot: &TelemetrySnapshot) -> HashMap<ObjectKind, HashMap<String, SharedString>> {
    let key = |object: &ProblemObject| {
        object_key(
            object.namespace.as_deref(),
            &object.name,
            object.uid.as_deref(),
        )
    };
    let mut said: HashMap<(ObjectKind, String), Vec<Said>> = HashMap::new();
    for problem in snapshot.counted_problems() {
        let severity = problem.severity();
        let object = ProblemObject::of_subject(&problem.id.subject, severity);
        let text = described(problem.summary(), problem.detail.as_ref(), problem.affected);
        let texts = said.entry((object.kind, key(&object))).or_default();
        if texts.iter().all(|(_, known)| *known != text) {
            texts.push((severity, text));
        }
    }
    let mut reasons: HashMap<ObjectKind, HashMap<String, SharedString>> = HashMap::new();
    for ((kind, key), mut texts) in said {
        texts.sort_by_key(|(severity, _)| Reverse(*severity));
        let texts: Vec<Cow<'static, str>> = texts.into_iter().map(|(_, text)| text).collect();
        let reason = texts.join("; ").into();
        reasons.entry(kind).or_default().insert(key, reason);
    }
    for object in snapshot.objects.objects().iter().filter(|o| o.grouped) {
        reasons
            .entry(object.kind)
            .or_default()
            .entry(key(object))
            .or_insert(SharedString::new_static(GROUPED));
    }
    reasons
}

/// What one cluster's feed says about one kind.
#[derive(Clone, Debug)]
enum KindProblems {
    Unchecked,
    Checked(Arc<Findings>),
}

/// The objects with problems on one cluster, per kind. Cheap to clone.
#[derive(Clone, Debug)]
pub struct ClusterProblems {
    by_kind: [KindProblems; ProblemListKind::ALL.len()],
    /// Why each kind was not checked, where that is known.
    unread: [Option<Arc<str>>; ProblemListKind::ALL.len()],
    /// Which kinds have neither answered nor failed yet.
    loading: [bool; ProblemListKind::ALL.len()],
}

impl Default for ClusterProblems {
    fn default() -> Self {
        Self::unchecked()
    }
}

impl ClusterProblems {
    /// Nothing is known: no feed, or one that cannot read the cluster now.
    pub fn unchecked() -> Self {
        Self {
            by_kind: ProblemListKind::ALL.map(|_| KindProblems::Unchecked),
            unread: Default::default(),
            loading: [false; ProblemListKind::ALL.len()],
        }
    }

    /// What `snapshot` says: core's count of each kind's problem objects
    /// ([`TelemetrySnapshot::kind_problems`]), with the hold-down the dashboard's tiles use. Last
    /// values kept from an unreachable cluster are not a check.
    pub fn read(snapshot: Option<&TelemetrySnapshot>) -> Self {
        let Some(snapshot) = snapshot else {
            return Self::unchecked();
        };
        let unread = ProblemListKind::ALL.map(|kind| kind.unread_in(snapshot).map(Arc::from));
        if !matches!(
            snapshot.availability,
            Availability::Checked | Availability::Partial
        ) {
            return Self {
                unread,
                ..Self::unchecked()
            };
        }
        let mut reasons = reasons(snapshot);
        let by_kind = ProblemListKind::ALL.map(|kind| {
            let object_kind = kind.object_kind();
            if !kind.read_in(snapshot) {
                return KindProblems::Unchecked;
            }
            let mut objects = CountedObjects::default();
            for object in snapshot.objects.objects() {
                if object.kind == object_kind {
                    objects.insert(
                        object.namespace.as_deref(),
                        &object.name,
                        object.uid.as_deref(),
                    );
                }
            }
            KindProblems::Checked(Arc::new(Findings {
                objects,
                tally: snapshot.kind_problems(object_kind).cloned(),
                judged: Arc::clone(&snapshot.checked),
                reasons: reasons.remove(&object_kind).unwrap_or_default(),
            }))
        });
        let starting = |watched| *snapshot.kind(watched) == KindCheck::Starting;
        let loading = ProblemListKind::ALL.map(|kind| {
            // A ScaledObject is judged with its HPA.
            starting(kind.watched())
                || (kind == ProblemListKind::ScaledObjects
                    && *snapshot.kind(kind.watched()) == KindCheck::Current
                    && starting(WatchedKind::HorizontalPodAutoscalers))
        });
        Self {
            by_kind,
            unread,
            loading,
        }
    }

    fn of(&self, kind: ProblemListKind) -> &KindProblems {
        &self.by_kind[kind as usize]
    }

    fn checked(&self, kind: ProblemListKind) -> bool {
        matches!(self.of(kind), KindProblems::Checked(_))
    }

    /// Core's count of `kind`'s problem objects, if it was checked and counted: a kind whose rows
    /// can be judged may still have none, as ExternalSecrets with an unverified target do.
    fn tally(&self, kind: ProblemListKind) -> Option<&KindTally> {
        match self.of(kind) {
            KindProblems::Unchecked => None,
            KindProblems::Checked(findings) => findings.tally.as_ref(),
        }
    }

    /// Whether `row` stays with the toggle on: a problem, of a kind that was not checked, or an
    /// object the feed has not judged yet.
    fn keeps(&self, kind: ProblemListKind, row: &Row) -> bool {
        match self.of(kind) {
            KindProblems::Unchecked => true,
            KindProblems::Checked(found) => {
                found
                    .objects
                    .matches(row.namespace.as_deref(), &row.name, &row.uid)
                    || !found.judged.contains(kind.watched(), &row.uid)
            }
        }
    }

    /// Whether `row` is kept only because the feed has not judged it yet.
    fn awaits_check(&self, kind: ProblemListKind, row: &Row) -> bool {
        match self.of(kind) {
            KindProblems::Unchecked => false,
            KindProblems::Checked(found) => {
                !found.judged.contains(kind.watched(), &row.uid)
                    && !found
                        .objects
                        .matches(row.namespace.as_deref(), &row.name, &row.uid)
            }
        }
    }

    /// The problems of `row` as the overview says them, if it has any.
    fn problem_of(&self, kind: ProblemListKind, row: &Row) -> Option<&SharedString> {
        let KindProblems::Checked(found) = self.of(kind) else {
            return None;
        };
        found.reasons.get(&*row.uid).or_else(|| {
            let by_name = CountedObjects::key(row.namespace.as_deref(), &row.name);
            found.reasons.get(&by_name)
        })
    }

    /// Why `row` is listed among problems: what is wrong with it, or that it was not checked, or
    /// that nothing is wrong any more.
    fn reason(&self, kind: ProblemListKind, row: &Row) -> SharedString {
        if let Some(problem) = self.problem_of(kind, row) {
            return problem.clone();
        }
        SharedString::new_static(if !self.checked(kind) {
            NOT_CHECKED
        } else if self.awaits_check(kind, row) {
            UNJUDGED
        } else {
            NO_LONGER
        })
    }

    /// Whether both hold the same values, compared by identity so that a pass is O(kinds).
    fn same(&self, other: &Self) -> bool {
        self.unread == other.unread
            && self.loading == other.loading
            && self
                .by_kind
                .iter()
                .zip(&other.by_kind)
                .all(|pair| match pair {
                    (KindProblems::Unchecked, KindProblems::Unchecked) => true,
                    (KindProblems::Checked(a), KindProblems::Checked(b)) => {
                        Arc::ptr_eq(a, b) || a == b
                    }
                    _ => false,
                })
    }
}

/// A navigation entry's problem count.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProblemBadge {
    /// `3`, `3+` when some clusters could not be checked, or `?` when none could.
    pub text: String,
    /// The same in words, for the tooltip and assistive technology.
    pub detail: String,
    /// Worst among the counted objects, unknown for `?`.
    pub severity: Option<ProblemSeverity>,
    /// Problem objects counted.
    found: usize,
    /// Some cluster could not be checked, so there may be more.
    partial: bool,
    /// Some cluster was checked.
    checked: bool,
    /// Every cluster not checked is still loading.
    loading: bool,
    /// Only the selected namespaces are counted.
    scoped: bool,
}

impl ProblemBadge {
    /// `None` when every cluster was checked and has no problem of this kind. `scoped`: only the
    /// selected namespaces are counted, which the detail says, so that it is not read against the
    /// cluster's own count (#1206).
    fn new(
        found: usize,
        severity: Option<ProblemSeverity>,
        unchecked: usize,
        clusters: usize,
        scoped: bool,
        loading: bool,
    ) -> Option<Self> {
        let checked = unchecked < clusters;
        let where_ = if scoped {
            " in the selected namespaces"
        } else {
            ""
        };
        if clusters == 0 || (found == 0 && unchecked == 0) {
            return None;
        }
        if found == 0 {
            let mut detail = format!("Problems cannot be checked{where_}");
            if clusters > 1 {
                detail.push_str(&format!(" on {unchecked} of {clusters} clusters"));
            }
            return Some(Self {
                text: "?".to_owned(),
                detail,
                severity: None,
                found,
                partial: true,
                checked,
                loading,
                scoped,
            });
        }
        let mut text = found.to_string();
        let mut detail = crate::ui::clusters::problem_count_label(found);
        detail.push_str(where_);
        if unchecked > 0 {
            text.push('+');
            detail.push_str(&format!(
                ", some checks couldn't run ({unchecked} of {clusters} clusters)"
            ));
        }
        Some(Self {
            text,
            detail,
            severity,
            found,
            partial: unchecked > 0,
            checked,
            loading,
            scoped,
        })
    }

    /// One badge over several kinds, each with the name it is listed by and its badge (`None`:
    /// checked, with no problem): the sum of their problem objects in the worst severity, naming
    /// which kinds. With nothing found, `?` only when none of them could be checked, else
    /// "partial" for those that failed, and nothing while they are only still loading. `None`
    /// for no badge.
    pub fn combined<'a>(
        kinds: impl IntoIterator<Item = (&'a str, Option<&'a Self>)>,
    ) -> Option<Self> {
        let mut found = 0;
        let mut severity = None;
        let mut partial = false;
        let mut scoped = false;
        let mut checked = false;
        let mut loading = true;
        let mut counted = Vec::new();
        let mut unchecked = Vec::new();
        for (label, badge) in kinds {
            let Some(badge) = badge else {
                checked = true;
                continue;
            };
            found += badge.found;
            severity = severity.max(badge.severity);
            partial |= badge.partial;
            scoped |= badge.scoped;
            checked |= badge.checked;
            if badge.found > 0 {
                counted.push(format!("{} {label}", badge.found));
            }
            if badge.partial {
                loading &= badge.loading;
                unchecked.push(label);
            }
        }
        if found == 0 && (!partial || (checked && loading)) {
            return None;
        }
        let where_ = if scoped {
            " in the selected namespaces"
        } else {
            ""
        };
        let failed = unchecked.join(", ");
        let (text, detail) = if found == 0 && !checked {
            (
                "?".to_owned(),
                format!("Problems cannot be checked{where_}: {failed}"),
            )
        } else if found == 0 {
            (
                "partial".to_owned(),
                format!("No problems found{where_}, some checks couldn't run ({failed})"),
            )
        } else {
            let mut text = found.to_string();
            let mut detail = format!(
                "{}{where_}: {}",
                crate::ui::clusters::problem_count_label(found),
                counted.join(", ")
            );
            if partial {
                text.push('+');
                detail.push_str(&format!(", some checks couldn't run ({failed})"));
            }
            (text, detail)
        };
        Some(Self {
            text,
            detail,
            severity,
            found,
            partial,
            checked,
            loading,
            scoped,
        })
    }
}

/// What the problems of one kind come to.
#[derive(Default)]
struct Count {
    found: usize,
    worst: Option<ProblemSeverity>,
    /// Clusters whose count is not known.
    unchecked: usize,
}

/// The objects of `kind` with a problem over `clusters`, in `namespaces` (all when empty).
fn count(kind: ProblemListKind, clusters: &[ClusterProblems], namespaces: &[String]) -> Count {
    let mut total = Count::default();
    for cluster in clusters {
        match cluster.tally(kind) {
            Some(tally) => {
                let (found, worst) = tally.summary_in_namespaces(namespaces);
                total.found += found as usize;
                total.worst = total.worst.max(worst);
            }
            None => total.unchecked += 1,
        }
    }
    total
}

fn badge(
    kind: ProblemListKind,
    clusters: &[ClusterProblems],
    namespaces: &[String],
) -> Option<ProblemBadge> {
    let count = count(kind, clusters, namespaces);
    let scoped = !namespaces.is_empty() && kind.namespaced();
    let loading = clusters
        .iter()
        .filter(|cluster| cluster.tally(kind).is_none())
        .all(|cluster| cluster.loading[kind as usize]);
    ProblemBadge::new(
        count.found,
        count.worst,
        count.unchecked,
        clusters.len(),
        scoped,
        loading,
    )
}

/// The navigation's badges over `clusters`, counting only `namespaces` (all when empty), the same
/// scope the list shows.
pub fn nav_badges(
    clusters: &[ClusterProblems],
    namespaces: &[String],
) -> HashMap<KindId, ProblemBadge> {
    ProblemListKind::ALL
        .into_iter()
        .filter_map(|kind| Some((kind.kind_id(), badge(kind, clusters, namespaces)?)))
        .collect()
}

/// One list's toggle, and what is known about the clusters it shows.
#[derive(Clone, Debug, Default)]
pub struct ProblemFilter {
    on: bool,
    clusters: HashMap<ClusterId, ClusterProblems>,
    /// Rows shown only because the feed has not judged them yet.
    awaiting: usize,
    /// An object asked for by name that the toggle hides.
    hidden_pick: Option<String>,
}

impl ProblemFilter {
    pub fn is_on(&self) -> bool {
        self.on
    }

    pub fn toggle(&mut self) {
        self.on = !self.on;
        self.awaiting = 0;
        self.hidden_pick = None;
    }

    /// Whether the toggle, with what is known now, hides `row` of `kind` on `cluster`.
    pub fn hides(&self, kind: &KindId, cluster: &str, row: &Row) -> bool {
        self.row_filter(kind, cluster)
            .is_some_and(|filter| !filter.keeps(row))
    }

    /// Remembers that the object `name` was asked for and the toggle hides it.
    pub fn note_hidden_pick(&mut self, name: &str) {
        self.hidden_pick = Some(name.to_owned());
    }

    pub fn clear_hidden_pick(&mut self) {
        self.hidden_pick = None;
    }

    /// With the toggle on, says that the object asked for is hidden.
    pub fn hidden_pick_note(&self) -> Option<String> {
        let name = self.hidden_pick.as_ref().filter(|_| self.on)?;
        Some(format!(
            "{name} has no problems, so it is hidden. Turn off Problems to open it."
        ))
    }

    /// Records how many shown rows the feed has not judged yet.
    pub fn set_awaiting(&mut self, rows: usize) {
        self.awaiting = rows;
    }

    /// With the toggle on, says that some rows have not been checked yet.
    pub fn awaiting_note(&self) -> Option<String> {
        match self.awaiting {
            _ if !self.on => None,
            0 => None,
            1 => Some("1 new row has not been checked for problems yet.".to_owned()),
            rows => Some(format!(
                "{rows} new rows have not been checked for problems yet."
            )),
        }
    }

    /// Takes the newest values. Returns whether the rows must be filtered again.
    pub fn update(&mut self, clusters: HashMap<ClusterId, ClusterProblems>) -> bool {
        let same = self.clusters.len() == clusters.len()
            && clusters
                .iter()
                .all(|(id, new)| self.clusters.get(id).is_some_and(|known| known.same(new)));
        self.clusters = clusters;
        !same
    }

    fn cluster(&self, cluster: &str) -> ClusterProblems {
        self.clusters.get(cluster).cloned().unwrap_or_default()
    }

    /// What a single-cluster job filters by. `None` with the toggle off or for another kind.
    pub fn row_filter(&self, kind: &KindId, cluster: &str) -> Option<RowFilter> {
        self.on.then(|| self.known(kind, cluster))?
    }

    /// What is known of the rows of `kind` on `cluster`, whether the toggle is on or not.
    pub(super) fn known(&self, kind: &KindId, cluster: &str) -> Option<RowFilter> {
        Some(RowFilter {
            kind: ProblemListKind::of(kind)?,
            problems: self.cluster(cluster),
        })
    }

    /// What a combined job filters by, one entry per member.
    pub fn member_filter<'a>(
        &self,
        kind: Option<&KindId>,
        members: impl Iterator<Item = &'a str>,
    ) -> Option<MemberFilter> {
        self.on.then(|| self.members_known(kind, members))?
    }

    /// What is known of the rows of `kind` on each member, whether the toggle is on or not.
    pub(super) fn members_known<'a>(
        &self,
        kind: Option<&KindId>,
        members: impl Iterator<Item = &'a str>,
    ) -> Option<MemberFilter> {
        Some(MemberFilter {
            kind: kind.and_then(ProblemListKind::of)?,
            members: members.map(|cluster| self.cluster(cluster)).collect(),
        })
    }

    /// `cluster`'s problems of `kind` in `namespaces`, counted as the navigation counts them,
    /// whether the toggle is on or not. `None` when it was checked and has none.
    pub fn member_badge(
        &self,
        kind: &KindId,
        cluster: &str,
        namespaces: &[String],
    ) -> Option<ProblemBadge> {
        let kind = ProblemListKind::of(kind)?;
        badge(kind, &[self.cluster(cluster)], namespaces)
    }

    /// `members` by their worst problem of `kind` and then how many they have, the ones that
    /// could not be checked before those without any. Equal ones keep their order.
    pub fn worst_first<'a>(
        &self,
        kind: &KindId,
        members: impl Iterator<Item = &'a str>,
        namespaces: &[String],
    ) -> Vec<ClusterId> {
        let Some(kind) = ProblemListKind::of(kind) else {
            return Vec::new();
        };
        let mut ranked: Vec<_> = members
            .map(|id| {
                let count = count(kind, &[self.cluster(id)], namespaces);
                let healthy = count.found == 0 && count.unchecked == 0;
                (Reverse(count.worst), Reverse(count.found), healthy, id)
            })
            .collect();
        ranked.sort_by_key(|&(worst, found, healthy, _)| (worst, found, healthy));
        ranked.into_iter().map(|(.., id)| id.to_owned()).collect()
    }

    /// Whether the toggle is hiding rows of `kind` on `cluster`.
    pub fn is_checked(&self, kind: &KindId, cluster: &str) -> bool {
        self.on && ProblemListKind::of(kind).is_some_and(|kind| self.cluster(cluster).checked(kind))
    }

    /// With the toggle on, says which of `clusters` (id, name on screen) could not be checked.
    pub fn unchecked_note<'a>(
        &self,
        kind: &KindId,
        label: &str,
        clusters: impl Iterator<Item = (&'a str, &'a str)>,
    ) -> Option<String> {
        let list_kind = ProblemListKind::of(kind).filter(|_| self.on)?;
        let clusters: Vec<(&str, &str)> = clusters.collect();
        // The clusters that share a cause are named together, in the order they are listed.
        let mut missing: Vec<(Option<Arc<str>>, Vec<&str>)> = Vec::new();
        for &(id, shown) in &clusters {
            let problems = self.cluster(id);
            if problems.checked(list_kind) {
                continue;
            }
            let why = problems.unread[list_kind as usize].clone();
            match missing.iter_mut().find(|(known, _)| *known == why) {
                Some((_, names)) => names.push(shown),
                None => missing.push((why, vec![shown])),
            }
        }
        let because = |why: &Option<Arc<str>>| {
            why.as_ref()
                .map_or(String::new(), |why| format!(" ({why})"))
        };
        let (first, _) = missing.first()?;
        if clusters.len() == 1 {
            return Some(format!(
                "Problems in {label} cannot be checked right now{}, so every row is shown.",
                because(first)
            ));
        }
        let unchecked: usize = missing.iter().map(|(_, names)| names.len()).sum();
        let rows = if unchecked == 1 {
            "all of its rows are shown"
        } else {
            "all of their rows are shown"
        };
        let named: Vec<String> = missing
            .iter()
            .map(|(why, names)| format!("{}{}", names.join(", "), because(why)))
            .collect();
        Some(format!(
            "Problems in {label} cannot be checked on {}, so {rows}.",
            named.join("; ")
        ))
    }
}

/// A single-cluster job's filter.
#[derive(Clone, Debug)]
pub struct RowFilter {
    kind: ProblemListKind,
    problems: ClusterProblems,
}

impl RowFilter {
    pub fn keeps(&self, row: &Row) -> bool {
        self.problems.keeps(self.kind, row)
    }

    /// Whether `row` is kept only because the feed has not judged it yet.
    pub fn awaits_check(&self, row: &Row) -> bool {
        self.problems.awaits_check(self.kind, row)
    }

    /// Why `row` is shown.
    pub(super) fn reason(&self, row: &Row) -> SharedString {
        self.problems.reason(self.kind, row)
    }
}

/// A combined job's filter.
#[derive(Clone, Debug)]
pub struct MemberFilter {
    kind: ProblemListKind,
    members: Vec<ClusterProblems>,
}

impl MemberFilter {
    /// A member with no entry was not checked, so its rows stay.
    pub fn keeps(&self, member: usize, row: &Row) -> bool {
        self.members
            .get(member)
            .is_none_or(|problems| problems.keeps(self.kind, row))
    }

    /// A member's problems in `namespaces`, as [`ProblemFilter::member_badge`] counts them.
    pub fn badge(&self, member: usize, namespaces: &[String]) -> Option<ProblemBadge> {
        let problems = self.members.get(member).cloned().unwrap_or_default();
        badge(self.kind, &[problems], namespaces)
    }

    /// Whether `row` is kept only because the feed has not judged it yet.
    pub fn awaits_check(&self, member: usize, row: &Row) -> bool {
        self.members
            .get(member)
            .is_some_and(|problems| problems.awaits_check(self.kind, row))
    }

    /// Why `row` of `member` is shown.
    pub(super) fn reason(&self, member: usize, row: &Row) -> SharedString {
        self.members
            .get(member)
            .map_or(SharedString::new_static(NOT_CHECKED), |problems| {
                problems.reason(self.kind, row)
            })
    }
}
