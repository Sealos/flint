//! The External Secrets screen (#941, ADR-0023, UP-129): summary counts, what needs attention and
//! the stores, for the operator's `ExternalSecret`, `ClusterExternalSecret`, `SecretStore` and
//! `ClusterSecretStore`.
//!
//! [`ScreenModel`] is a plain view model built from core's [`Inventory`] and [`Assessment`], so
//! every state can be tested without a window. [`ExternalSecretsView`] reads the inventory (on
//! opening and every [`READ_EVERY`] while open) and draws the model. A row opens the object in
//! the existing detail view.
//!
//! Nothing here reads a Secret's values: the model holds only what core's inventory keeps
//! (names, plain-identifier reasons, and whether a target Secret exists).

// module-tests: external_secrets_tests.rs

use std::time::Duration;

use flint_core::ClusterId;
use flint_core::external_secrets::{
    Assessment, EsKind, EsoKinds, Failure, Finding, Inventory, KindCount, ReadGap, SecretStore,
    StoreKey,
};
use flint_core::handle::CoreHandle;
use flint_core::table::human_duration;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, Sizable as _, Theme, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use jiff::Timestamp;

use super::registry::{self, OpenObject};

/// How often the open screen reads the cluster again.
pub const READ_EVERY: Duration = Duration::from_secs(30);
/// The most rows the needs-attention list and the stores table show each.
pub const MAX_ROWS: usize = 100;
/// The longest text of a cluster's, in characters, before it is cut.
const MAX_TEXT_CHARS: usize = 200;
/// Failing namespaces named in one message before "and N more".
const NAMESPACES_NAMED: usize = 3;
/// What a cell shows in place of a time or value it does not have.
pub const NO_VALUE: &str = "—";

pub const LOADING: &str = "Loading External Secrets…";
pub const DISCONNECTED: &str =
    "Not connected. Connect to this cluster to see its External Secrets.";
pub const FORBIDDEN: &str =
    "You are not allowed to list External Secrets resources on this cluster.";
pub const EMPTY: &str = "The External Secrets operator is installed, but this cluster has no \
                         ExternalSecrets or secret stores yet.";
pub const NOTHING_TO_ATTEND: &str = "Nothing needs attention.";
pub const NO_STORES: &str = "No secret stores.";

/// Which cluster and API server a row's click is for, so a click from an old frame cannot open an
/// object on another cluster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenScope {
    pub cluster: String,
    pub server: Option<String>,
}

/// One successful read, and its judgement.
#[derive(Debug, Clone, PartialEq)]
pub struct Loaded {
    pub inventory: Inventory,
    pub assessment: Assessment,
    pub at: Timestamp,
}

impl Loaded {
    pub fn new(inventory: Inventory, at: Timestamp) -> Self {
        let assessment = inventory.assess(at);
        Loaded {
            inventory,
            assessment,
            at,
        }
    }
}

/// What the screen is in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// The first read has not finished.
    Loading,
    /// The cluster is not connected and nothing was read before.
    Disconnected,
    /// RBAC does not allow listing any of the kinds.
    Forbidden,
    /// Nothing could be read; the text says why.
    Unreadable(String),
    /// The kinds are served and listed, with nothing in them.
    Empty,
    /// There is something to show.
    Ready,
}

/// What the screen is built from.
#[derive(Debug, Clone, Copy)]
pub struct Input<'a> {
    pub loaded: Option<&'a Loaded>,
    /// Why the latest read failed, when it did.
    pub read_error: Option<&'a str>,
    pub connected: bool,
    pub now: Timestamp,
    pub scope: &'a OpenScope,
}

/// One kind's count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CountRow {
    pub kind: EsKind,
    pub label: &'static str,
    /// `None` when the kind could not be counted.
    pub total: Option<usize>,
    pub failing: usize,
    /// The count as shown (`12, 2 failing`, `No access`).
    pub text: String,
}

impl CountRow {
    pub fn description(&self) -> String {
        format!("{}: {}", self.label, self.text)
    }
}

/// One failing resource.
#[derive(Debug, Clone, PartialEq)]
pub struct AttentionRow {
    /// The element id: `external-secrets-attention-<kind>-<namespace>-<name>`.
    pub id: String,
    pub kind: EsKind,
    pub name: String,
    pub namespace: Option<String>,
    /// What is wrong, in a word or two (`Sync failed`).
    pub failure: String,
    pub message: String,
    /// Since it last synced, where it is known.
    pub last_synced: String,
    pub open: OpenObject,
}

impl AttentionRow {
    pub fn description(&self) -> String {
        format!(
            "{} {} in {}: {}. {}",
            self.kind.kind(),
            self.name,
            self.namespace.as_deref().unwrap_or("the cluster"),
            self.failure,
            self.message
        )
    }
}

/// One store and how many `ExternalSecret`s read through it.
#[derive(Debug, Clone, PartialEq)]
pub struct StoreRow {
    /// The element id: `external-secrets-store-<kind>-<namespace>-<name>`.
    pub id: String,
    pub kind: EsKind,
    pub name: String,
    pub namespace: Option<String>,
    /// The backend (`vault`), or [`NO_VALUE`].
    pub provider: String,
    pub readers: usize,
    /// `Ready`, `Not ready` or `Unknown`.
    pub ready: &'static str,
    pub open: OpenObject,
}

impl StoreRow {
    pub fn description(&self) -> String {
        format!(
            "{} {}, {}, {}, read by {} ExternalSecrets",
            self.kind.kind(),
            self.name,
            self.provider,
            self.ready.to_lowercase(),
            self.readers
        )
    }
}

/// Everything the view draws.
#[derive(Debug, Clone, PartialEq)]
pub struct ScreenModel {
    pub status: Status,
    /// Said above the lists when what they show may be out of date.
    pub stale: Option<String>,
    pub counts: Vec<CountRow>,
    pub attention: Vec<AttentionRow>,
    /// Failing resources beyond [`MAX_ROWS`].
    pub attention_more: usize,
    pub stores: Vec<StoreRow>,
    pub stores_more: usize,
    /// Said under the lists when something could not be checked.
    pub notes: Vec<String>,
}

impl ScreenModel {
    pub fn build(input: &Input) -> ScreenModel {
        let mut model = ScreenModel {
            status: Status::Loading,
            stale: None,
            counts: Vec::new(),
            attention: Vec::new(),
            attention_more: 0,
            stores: Vec::new(),
            stores_more: 0,
            notes: Vec::new(),
        };
        let Some(loaded) = input.loaded else {
            model.status = match (input.connected, input.read_error) {
                (false, _) => Status::Disconnected,
                (true, Some(why)) => Status::Unreadable(clean(why)),
                (true, None) => Status::Loading,
            };
            return model;
        };
        model.status = status_of(loaded);
        model.stale = stale_text(input, loaded);
        if !matches!(model.status, Status::Ready) {
            return model;
        }
        let assessment = &loaded.assessment;
        model.counts = EsKind::ALL
            .into_iter()
            .filter_map(|kind| count_row(kind, assessment))
            .collect();
        let findings = &assessment.findings;
        model.attention = findings
            .iter()
            .take(MAX_ROWS)
            .map(|finding| attention_row(finding, loaded, input))
            .collect();
        model.attention_more = findings.len().saturating_sub(MAX_ROWS);
        let mut stores = store_rows(loaded, input.scope);
        model.stores_more = stores.len().saturating_sub(MAX_ROWS);
        stores.truncate(MAX_ROWS);
        model.stores = stores;
        model.notes = notes(loaded);
        model
    }
}

fn status_of(loaded: &Loaded) -> Status {
    let inventory = &loaded.inventory;
    let reads: Vec<_> = EsKind::ALL
        .into_iter()
        .map(|kind| inventory.read_state(kind))
        .filter(|read| !matches!(read, flint_core::external_secrets::KindRead::NotServed))
        .collect();
    let gaps: Vec<&ReadGap> = reads
        .iter()
        .filter_map(|read| match read {
            flint_core::external_secrets::KindRead::Unreadable(gap) => Some(gap),
            _ => None,
        })
        .collect();
    if !reads.is_empty() && gaps.len() == reads.len() {
        return if gaps.iter().all(|gap| **gap == ReadGap::Forbidden) {
            Status::Forbidden
        } else {
            let gap = gaps
                .iter()
                .find(|gap| ***gap != ReadGap::Forbidden)
                .map_or_else(String::new, |gap| gap_text(gap));
            Status::Unreadable(gap)
        };
    }
    let empty = inventory.external_secrets.items().is_empty()
        && inventory.cluster_external_secrets.items().is_empty()
        && inventory.secret_stores.items().is_empty()
        && inventory.cluster_secret_stores.items().is_empty();
    if empty && gaps.is_empty() {
        Status::Empty
    } else {
        Status::Ready
    }
}

/// What the screen says when its data is older than the cluster.
fn stale_text(input: &Input, loaded: &Loaded) -> Option<String> {
    let why = if !input.connected {
        "The cluster is not connected.".to_owned()
    } else {
        format!(
            "The latest read failed: {}.",
            clean(input.read_error?).trim_end_matches('.')
        )
    };
    let age = human_duration(input.now.duration_since(loaded.at).as_secs());
    Some(format!("Showing what was read {age} ago. {why}"))
}

fn gap_text(gap: &ReadGap) -> String {
    match gap {
        ReadGap::Forbidden => "no access".to_owned(),
        ReadGap::TimedOut => "the cluster did not answer in time".to_owned(),
        ReadGap::Failed(text) => clean(text.as_str()),
    }
}

fn kind_label(kind: EsKind) -> &'static str {
    match kind {
        EsKind::ExternalSecret => "External Secrets",
        EsKind::ClusterExternalSecret => "Cluster External Secrets",
        EsKind::SecretStore => "Secret Stores",
        EsKind::ClusterSecretStore => "Cluster Secret Stores",
    }
}

fn count_row(kind: EsKind, assessment: &Assessment) -> Option<CountRow> {
    let (total, failing, text) = match assessment.counts.get(&kind)? {
        KindCount::NotServed => return None,
        KindCount::Counted { total, failing } => (
            Some(*total),
            *failing,
            if *failing == 0 {
                total.to_string()
            } else {
                format!("{total}, {failing} failing")
            },
        ),
        KindCount::Unreadable(ReadGap::Forbidden) => (None, 0, "No access".to_owned()),
        KindCount::Unreadable(_) => (None, 0, "Cannot be read".to_owned()),
    };
    Some(CountRow {
        kind,
        label: kind_label(kind),
        total,
        failing,
        text,
    })
}

fn open_object(kind: EsKind, namespace: Option<&str>, name: &str, scope: &OpenScope) -> OpenObject {
    OpenObject {
        kind: kind.id().to_string(),
        namespace: namespace.map(str::to_owned),
        name: name.to_owned(),
        cluster: Some(scope.cluster.clone()),
        server: scope.server.clone(),
    }
}

fn row_id(prefix: &str, kind: EsKind, namespace: Option<&str>, name: &str) -> String {
    format!(
        "{prefix}-{}-{}-{name}",
        kind.plural(),
        namespace.unwrap_or("_")
    )
}

fn attention_row(finding: &Finding, loaded: &Loaded, input: &Input) -> AttentionRow {
    let subject = &finding.subject;
    let namespace = subject.namespace.as_deref();
    let mut message = finding
        .failures
        .iter()
        .map(|failure| failure_message(failure, input.now))
        .collect::<Vec<_>>()
        .join(" ");
    if let Some(behind) = &finding.behind {
        message.push_str(&format!(
            " Behind {} {}.",
            behind.kind.kind(),
            clean(&behind.name)
        ));
    }
    let last_synced = loaded
        .inventory
        .external_secrets
        .items()
        .iter()
        .find(|es| Some(es.namespace.as_str()) == namespace && es.name == subject.name)
        .and_then(|es| es.refresh_time)
        .map_or_else(
            || NO_VALUE.to_owned(),
            |at| human_duration(input.now.duration_since(at).as_secs()),
        );
    AttentionRow {
        id: row_id(
            "external-secrets-attention",
            subject.kind,
            namespace,
            &subject.name,
        ),
        kind: subject.kind,
        name: clean(&subject.name),
        namespace: namespace.map(clean),
        failure: finding
            .failures
            .iter()
            .map(failure_label)
            .collect::<Vec<_>>()
            .join(", "),
        message,
        last_synced,
        open: open_object(subject.kind, namespace, &subject.name, input.scope),
    }
}

fn failure_label(failure: &Failure) -> &'static str {
    match failure {
        Failure::SyncFailed { .. } => "Sync failed",
        Failure::StoreNotReady { .. } => "Store not ready",
        Failure::NamespacesFailing { .. } => "Namespaces failing",
        Failure::TargetMissing { .. } => "Target Secret missing",
        Failure::Stale(_) => "Stale",
    }
}

fn failure_message(failure: &Failure, now: Timestamp) -> String {
    let reason = |reason: &Option<String>, fallback: &str| match reason {
        Some(reason) => format!("{fallback} ({reason})."),
        None => format!("{fallback}."),
    };
    match failure {
        Failure::SyncFailed { reason: r } => reason(r, "The last sync failed"),
        Failure::StoreNotReady { reason: r } => reason(r, "The store is not ready"),
        Failure::NamespacesFailing { namespaces } => {
            let named: Vec<String> = namespaces
                .iter()
                .take(NAMESPACES_NAMED)
                .map(|ns| clean(ns))
                .collect();
            let more = namespaces.len().saturating_sub(NAMESPACES_NAMED);
            if more == 0 {
                format!("Failing in {}.", named.join(", "))
            } else {
                format!("Failing in {} and {more} more.", named.join(", "))
            }
        }
        Failure::TargetMissing { secret } => {
            format!("The target Secret {} does not exist.", clean(secret))
        }
        Failure::Stale(stale) => format!(
            "Last synced {} ago; it refreshes every {}.",
            human_duration(now.duration_since(stale.last_synced).as_secs()),
            human_duration(stale.interval.as_secs()),
        ),
    }
}

fn store_rows(loaded: &Loaded, scope: &OpenScope) -> Vec<StoreRow> {
    let inventory = &loaded.inventory;
    let mut stores: Vec<&SecretStore> = inventory
        .secret_stores
        .items()
        .iter()
        .chain(inventory.cluster_secret_stores.items())
        .collect();
    stores.sort_by(|a, b| a.key.cmp(&b.key));
    stores
        .into_iter()
        .map(|store| {
            let kind = store.key.kind();
            let namespace = store.key.namespace();
            StoreRow {
                id: row_id("external-secrets-store", kind, namespace, &store.key.name),
                kind,
                name: clean(&store.key.name),
                namespace: namespace.map(clean),
                provider: store
                    .provider
                    .clone()
                    .unwrap_or_else(|| NO_VALUE.to_owned()),
                readers: readers(&store.key, inventory),
                ready: match &store.ready {
                    flint_core::external_secrets::Readiness::Ready { .. } => "Ready",
                    flint_core::external_secrets::Readiness::NotReady { .. } => "Not ready",
                    flint_core::external_secrets::Readiness::Unknown => "Unknown",
                },
                open: open_object(kind, namespace, &store.key.name, scope),
            }
        })
        .collect()
}

/// How many `ExternalSecret`s read through `key`.
fn readers(key: &StoreKey, inventory: &Inventory) -> usize {
    inventory
        .external_secrets
        .items()
        .iter()
        .filter(|es| es.stores.contains(key))
        .count()
}

fn notes(loaded: &Loaded) -> Vec<String> {
    let unchecked = loaded.assessment.targets_unchecked.len();
    if unchecked == 0 {
        return Vec::new();
    }
    vec![format!(
        "{unchecked} target Secret{} could not be checked, so {} not judged missing.",
        if unchecked == 1 { "" } else { "s" },
        if unchecked == 1 { "it is" } else { "they are" },
    )]
}

/// Text from a cluster on one line, cut short: its control characters cannot break a row.
fn clean(text: &str) -> String {
    let mut chars = text.chars();
    let mut out: String = chars
        .by_ref()
        .take(MAX_TEXT_CHARS)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

/// The screen for one cluster.
pub struct ExternalSecretsView {
    core: CoreHandle,
    cluster: ClusterId,
    scope: OpenScope,
    kinds: EsoKinds,
    loaded: Option<Loaded>,
    read_error: Option<String>,
    connected: bool,
    focus: FocusHandle,
    scroll: ScrollHandle,
    _reads: Task<()>,
}

impl ExternalSecretsView {
    pub fn new(
        core: CoreHandle,
        cluster: ClusterId,
        server: Option<String>,
        kinds: EsoKinds,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut view = Self::without_reads(core, cluster, server, kinds, cx);
        view._reads = view.start_reads(cx);
        view
    }

    /// A view that reads nothing: tests hand it what was read ([`Self::apply`]).
    pub(in crate::ui) fn without_reads(
        core: CoreHandle,
        cluster: ClusterId,
        server: Option<String>,
        kinds: EsoKinds,
        cx: &mut Context<Self>,
    ) -> Self {
        ExternalSecretsView {
            core,
            scope: OpenScope {
                cluster: cluster.clone(),
                server,
            },
            cluster,
            kinds,
            loaded: None,
            read_error: None,
            connected: true,
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            _reads: Task::ready(()),
        }
    }

    /// Reads now, then again every [`READ_EVERY`]. Nothing is read while the cluster is not
    /// connected.
    fn start_reads(&self, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                let Ok(asked) = this.update(cx, |view, _| {
                    view.connected
                        .then(|| (view.core.clone(), view.cluster.clone(), view.kinds.clone()))
                }) else {
                    return;
                };
                if let Some((core, cluster, kinds)) = asked {
                    let result = core.external_secrets(&cluster, kinds).await;
                    if this
                        .update(cx, |view, cx| view.apply(result, Timestamp::now(), cx))
                        .is_err()
                    {
                        return;
                    }
                }
                cx.background_executor().timer(READ_EVERY).await;
            }
        })
    }

    /// What the cluster answered at `now`. A failed read keeps what was read before, which then
    /// shows as out of date.
    pub fn apply(
        &mut self,
        result: Result<Inventory, String>,
        now: Timestamp,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(inventory) => {
                self.loaded = Some(Loaded::new(inventory, now));
                self.read_error = None;
            }
            Err(why) => self.read_error = Some(why),
        }
        cx.notify();
    }

    /// Whether the cluster is connected. Coming back reads at once.
    pub fn set_connected(&mut self, connected: bool, cx: &mut Context<Self>) {
        if self.connected == connected {
            return;
        }
        self.connected = connected;
        if connected {
            self._reads = self.start_reads(cx);
        }
        cx.notify();
    }

    pub fn model_at(&self, now: Timestamp) -> ScreenModel {
        ScreenModel::build(&Input {
            loaded: self.loaded.as_ref(),
            read_error: self.read_error.as_deref(),
            connected: self.connected,
            now,
            scope: &self.scope,
        })
    }
}

impl Focusable for ExternalSecretsView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

fn section(title: &'static str, theme: &Theme) -> Div {
    v_flex().gap_2().w_full().min_w_0().child(
        div()
            .text_sm()
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme.muted_foreground)
            .child(title),
    )
}

fn note(id: &'static str, text: String, color: Hsla) -> impl IntoElement {
    div()
        .id(id)
        .aria_label(text.clone())
        .text_sm()
        .text_color(color)
        .child(text)
        .test_support()
}

fn cell(width: Option<f32>, text: impl Into<SharedString>, theme: &Theme) -> Div {
    div()
        .when_some(width, |el, width| el.w(px(width)).flex_none())
        .when(width.is_none(), |el| el.flex_1())
        .min_w_0()
        .truncate()
        .text_color(theme.foreground)
        .child(text.into())
}

fn heading(columns: &[(Option<f32>, &'static str)], theme: &Theme) -> Div {
    h_flex()
        .w_full()
        .gap_3()
        .px_2()
        .text_xs()
        .text_color(theme.muted_foreground)
        .children(columns.iter().map(|(width, label)| {
            div()
                .when_some(*width, |el, width| el.w(px(width)).flex_none())
                .when(width.is_none(), |el| el.flex_1())
                .min_w_0()
                .truncate()
                .child(*label)
        }))
}

fn counts_section(counts: &[CountRow], theme: &Theme) -> impl IntoElement {
    h_flex()
        .id("external-secrets-counts")
        .flex_wrap()
        .gap_2()
        .w_full()
        .children(counts.iter().map(|count| {
            v_flex()
                .id(("external-secrets-count", count.kind as usize))
                .aria_label(count.description())
                .min_w(px(150.))
                .gap_1()
                .p_3()
                .rounded(theme.radius)
                .border_1()
                .border_color(if count.failing > 0 {
                    theme.danger
                } else {
                    theme.border
                })
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(count.label),
                )
                .child(
                    div()
                        .text_lg()
                        .when(count.failing > 0, |el| el.text_color(theme.danger))
                        .child(count.text.clone()),
                )
                .test_support()
        }))
}

const ATTENTION_COLUMNS: [(Option<f32>, &str); 6] = [
    (Some(150.), "Kind"),
    (None, "Name"),
    (Some(140.), "Namespace"),
    (Some(150.), "Type"),
    (None, "Message"),
    (Some(80.), "Last synced"),
];

fn attention_section(model: &ScreenModel, theme: &Theme) -> impl IntoElement {
    let body = if model.attention.is_empty() {
        note(
            "external-secrets-attention-empty",
            NOTHING_TO_ATTEND.to_owned(),
            theme.muted_foreground,
        )
        .into_any_element()
    } else {
        v_flex()
            .id("external-secrets-attention")
            .w_full()
            .gap_px()
            .child(heading(&ATTENTION_COLUMNS, theme))
            .children(
                model
                    .attention
                    .iter()
                    .map(|row| attention_row_view(row, theme)),
            )
            .when(model.attention_more > 0, |el| {
                el.child(note(
                    "external-secrets-attention-more",
                    format!("And {} more.", model.attention_more),
                    theme.muted_foreground,
                ))
            })
            .into_any_element()
    };
    section("Needs attention", theme).child(body)
}

fn attention_row_view(row: &AttentionRow, theme: &Theme) -> impl IntoElement {
    Button::new(SharedString::from(row.id.clone()))
        .accessibility_label(format!("Open {}", row.description()))
        .ghost()
        .small()
        .w_full()
        .child(
            h_flex()
                .w_full()
                .min_w_0()
                .gap_3()
                .text_xs()
                .child(cell(Some(150.), row.kind.kind(), theme))
                .child(cell(None, row.name.clone(), theme))
                .child(cell(
                    Some(140.),
                    row.namespace.clone().unwrap_or_else(|| NO_VALUE.to_owned()),
                    theme,
                ))
                .child(cell(Some(150.), row.failure.clone(), theme).text_color(theme.danger))
                .child(cell(None, row.message.clone(), theme).text_color(theme.muted_foreground))
                .child(cell(Some(80.), row.last_synced.clone(), theme)),
        )
        .on_click(registry::on_click(row.open.clone()))
}

const STORE_COLUMNS: [(Option<f32>, &str); 6] = [
    (Some(150.), "Kind"),
    (None, "Name"),
    (Some(140.), "Namespace"),
    (Some(120.), "Provider"),
    (Some(90.), "Status"),
    (Some(110.), "Read by"),
];

fn stores_section(model: &ScreenModel, theme: &Theme) -> impl IntoElement {
    let body = if model.stores.is_empty() {
        note(
            "external-secrets-stores-empty",
            NO_STORES.to_owned(),
            theme.muted_foreground,
        )
        .into_any_element()
    } else {
        v_flex()
            .id("external-secrets-stores")
            .w_full()
            .gap_px()
            .child(heading(&STORE_COLUMNS, theme))
            .children(model.stores.iter().map(|row| store_row_view(row, theme)))
            .when(model.stores_more > 0, |el| {
                el.child(note(
                    "external-secrets-stores-more",
                    format!("And {} more.", model.stores_more),
                    theme.muted_foreground,
                ))
            })
            .into_any_element()
    };
    section("Stores", theme).child(body)
}

fn store_row_view(row: &StoreRow, theme: &Theme) -> impl IntoElement {
    Button::new(SharedString::from(row.id.clone()))
        .accessibility_label(format!("Open {}", row.description()))
        .ghost()
        .small()
        .w_full()
        .child(
            h_flex()
                .w_full()
                .min_w_0()
                .gap_3()
                .text_xs()
                .child(cell(Some(150.), row.kind.kind(), theme))
                .child(cell(None, row.name.clone(), theme))
                .child(cell(
                    Some(140.),
                    row.namespace.clone().unwrap_or_else(|| NO_VALUE.to_owned()),
                    theme,
                ))
                .child(cell(Some(120.), row.provider.clone(), theme))
                .child(
                    cell(Some(90.), row.ready, theme)
                        .when(row.ready == "Not ready", |el| el.text_color(theme.danger)),
                )
                .child(cell(Some(110.), row.readers.to_string(), theme)),
        )
        .on_click(registry::on_click(row.open.clone()))
}

impl Render for ExternalSecretsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let model = self.model_at(Timestamp::now());
        let theme = cx.theme();
        let message = match &model.status {
            Status::Loading => Some((LOADING.to_owned(), theme.muted_foreground)),
            Status::Disconnected => Some((DISCONNECTED.to_owned(), theme.muted_foreground)),
            Status::Forbidden => Some((FORBIDDEN.to_owned(), theme.danger)),
            Status::Unreadable(why) => Some((
                format!("External Secrets could not be read: {why}."),
                theme.danger,
            )),
            Status::Empty => Some((EMPTY.to_owned(), theme.muted_foreground)),
            Status::Ready => None,
        };
        v_flex()
            .id("external-secrets")
            .track_focus(&self.focus)
            .size_full()
            .min_w_0()
            .p_4()
            .gap_4()
            .bg(theme.background)
            .text_color(theme.foreground)
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .child(div().text_lg().child("External Secrets"))
            .when_some(model.stale.clone(), |el, text| {
                el.child(note("external-secrets-stale", text, theme.warning))
            })
            .when_some(message, |el, (text, color)| {
                el.child(note("external-secrets-status", text, color))
            })
            .when(matches!(model.status, Status::Ready), |el| {
                el.child(counts_section(&model.counts, theme))
                    .child(attention_section(&model, theme))
                    .child(stores_section(&model, theme))
                    .children(
                        model.notes.iter().enumerate().map(|(i, text)| {
                            note_numbered(i, text.clone(), theme.muted_foreground)
                        }),
                    )
            })
    }
}

fn note_numbered(index: usize, text: String, color: Hsla) -> impl IntoElement {
    div()
        .id(("external-secrets-note", index))
        .aria_label(text.clone())
        .text_sm()
        .text_color(color)
        .child(text)
        .test_support()
}

#[cfg(any(test, feature = "automation"))]
#[path = "external_secrets_state.rs"]
mod state;

#[cfg(test)]
#[path = "external_secrets_tests.rs"]
mod tests;
