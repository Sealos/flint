//! The External Secrets screen (#941, ADR-0023, UP-129): summary counts, what needs attention and
//! the stores, for the operator's `ExternalSecret`, `ClusterExternalSecret`, `SecretStore` and
//! `ClusterSecretStore`.
//!
//! [`ScreenModel`] is a plain view model built from core's [`Inventory`] and [`Assessment`], so
//! every state can be tested without a window. [`ExternalSecretsView`] reads the inventory (on
//! opening and every [`READ_EVERY`] while it is shown and the cluster connected) and draws the
//! model. The kinds' lists show as soon as they arrive; the target Secrets are checked after.
//! Every read is pinned to the definition the screen opened on ([`ReadPin`]): once the context
//! is repointed or paused, reads are refused before anything is sent, and the rows read before
//! stay, marked out of date. A row opens the object in the existing detail view.
//!
//! Nothing here reads a Secret's values: the model holds only what core's inventory keeps
//! (names, plain-identifier reasons, and whether a target Secret exists).
//!
//! A failing `ExternalSecret` can be refreshed, and so can everything failing or stale behind a
//! store (UP-131): each row offers it while the screen reads, and the workspace reviews it on the
//! screen's pin ([`ExternalSecretsView::refresh_pin`], `workspace_es_refresh`).

// module-tests: external_secrets_tests.rs

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::time::Duration;

use flint_core::ClusterId;
use flint_core::external_secrets::refresh::{self, RefreshResult, RefreshTarget};
use flint_core::external_secrets::{
    Assessment, EsKind, EsoKinds, Failure, Finding, Inventory, KindCount, KindRead, ReadGap,
    SecretPresence, SecretStore, StoreKey, StoreScope, targets_to_check,
};
use flint_core::handle::{CoreHandle, PinnedReadError, ReadPin, SlotBinding};
use flint_core::table::human_duration;
use flint_core::write::ReadBinding;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, Theme, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use jiff::Timestamp;

use super::external_secrets_batches::{Batch, Batches};
use super::external_secrets_rows::{ATTENTION_LIST, OPEN_GROUP_UP_TO, STORES_LIST, grouped};
pub use super::external_secrets_rows::{MAX_ROWS, Opened};
use super::external_secrets_tiles::{Tile, Tone, tiles};
use super::focus::{RevealBlocks, Reveals, link_focus_then};
use super::registry::{
    self, OpenObject, RefreshExternalSecret, RefreshExternalSecretsBehindStore,
    ShowMoreExternalSecrets, ToggleExternalSecretsGroup,
};
use super::write_binding::ConnectionGuard;

/// How often the open screen reads the cluster again.
pub const READ_EVERY: Duration = Duration::from_secs(30);
/// How often the screen draws again, so the ages it shows keep up while nothing is read.
pub const AGE_EVERY: Duration = Duration::from_secs(30);
/// The longest text of a cluster's, in characters, before it is cut.
const MAX_TEXT_CHARS: usize = 200;
/// Failing namespaces named in one message before "and N more".
const NAMESPACES_NAMED: usize = 3;
/// What a cell shows in place of a time or value it does not have.
pub const NO_VALUE: &str = "—";
/// What the Read by column shows when the `ExternalSecret`s could not be listed.
pub const UNKNOWN: &str = "Unknown";

pub const LOADING: &str = "Loading External Secrets…";
pub const DISCONNECTED: &str =
    "Not connected. Connect to this cluster to see its External Secrets.";
pub const FORBIDDEN: &str =
    "You are not allowed to list External Secrets resources on this cluster.";
pub const EMPTY: &str = "The External Secrets operator is installed, but this cluster has no \
                         ExternalSecrets or secret stores yet.";
/// Said in place of [`EMPTY`] when that is an old answer.
pub const WAS_EMPTY: &str = "There were no ExternalSecrets or secret stores.";
pub const NOTHING_TO_ATTEND: &str = "Nothing needs attention.";
/// Said in place of [`NOTHING_TO_ATTEND`] while something was not read or checked.
pub const NOTHING_FOUND: &str = "No failures found in what could be checked.";
pub const NO_STORES: &str = "No secret stores.";
pub const CHECKING_TARGETS: &str = "Checking target Secrets…";
/// Said of rows read before a disconnect, until everything has been read again.
pub const NOT_READ_SINCE: &str =
    "Showing what was read before the connection was lost; not all of it has been read again yet.";
/// Why a kind discovery has just added has no rows.
const NOT_READ_YET: &str = "not read yet";
pub const CHANGED: &str = "This cluster's kubeconfig entry changed since the screen opened, so \
                           nothing more is read from it. Open External Secrets again to read it \
                           as it is now.";
pub const PAUSED: &str = "This cluster's kubeconfig entry changed and is not confirmed yet, so \
                          nothing is read until it is.";

/// Which cluster and API server a row's click is for, so a click from an old frame cannot open an
/// object on another cluster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenScope {
    pub cluster: String,
    pub server: Option<String>,
}

/// Why the cluster refused to be read on the screen's pin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// The context is gone or repointed: nothing more is read on this screen.
    Changed,
    /// The context is paused until its kubeconfig is confirmed: reads resume once it is, if it
    /// is still the definition the screen opened on.
    Paused,
}

impl Refused {
    pub(in crate::ui) fn text(self) -> &'static str {
        match self {
            Refused::Changed => CHANGED,
            Refused::Paused => PAUSED,
        }
    }
}

/// A kind's rows kept from an earlier read, as the latest could not list the kind.
#[derive(Debug, Clone, PartialEq)]
pub struct Kept {
    /// When the rows kept were read.
    pub since: Timestamp,
    /// Why the latest read could not list the kind.
    pub gap: ReadGap,
}

/// What was read, and its judgement.
#[derive(Debug, Clone, PartialEq)]
pub struct Loaded {
    pub inventory: Inventory,
    pub assessment: Assessment,
    pub at: Timestamp,
    /// The kinds whose rows are from an earlier read.
    pub kept: BTreeMap<EsKind, Kept>,
}

impl Loaded {
    pub fn new(inventory: Inventory, at: Timestamp) -> Self {
        let assessment = inventory.assess(at);
        Loaded {
            inventory,
            assessment,
            at,
            kept: BTreeMap::new(),
        }
    }

    /// `fresh`, read at `at`, over what was read before: a kind `fresh` could not list keeps
    /// the rows `previous` had for it, marked with when they were read, so a read that fails
    /// does not wipe what was known. The target Secrets of kept `ExternalSecret`s are kept with
    /// them.
    pub fn merge(previous: Option<&Loaded>, mut fresh: Inventory, at: Timestamp) -> Self {
        let mut kept = BTreeMap::new();
        if let Some(previous) = previous {
            let old = &previous.inventory;
            let gaps = [
                (
                    EsKind::ExternalSecret,
                    keep(&mut fresh.external_secrets, &old.external_secrets),
                ),
                (
                    EsKind::ClusterExternalSecret,
                    keep(
                        &mut fresh.cluster_external_secrets,
                        &old.cluster_external_secrets,
                    ),
                ),
                (
                    EsKind::SecretStore,
                    keep(&mut fresh.secret_stores, &old.secret_stores),
                ),
                (
                    EsKind::ClusterSecretStore,
                    keep(&mut fresh.cluster_secret_stores, &old.cluster_secret_stores),
                ),
            ];
            for (kind, gap) in gaps {
                if let Some(gap) = gap {
                    let since = previous.kept.get(&kind).map_or(previous.at, |k| k.since);
                    kept.insert(kind, Kept { since, gap });
                }
            }
            if kept.contains_key(&EsKind::ExternalSecret) {
                fresh.secrets = old.secrets.clone();
            }
        }
        let mut loaded = Loaded::new(fresh, at);
        loaded.kept = kept;
        loaded
    }

    /// What the target checks found, judged again.
    fn set_secrets(&mut self, secrets: SecretPresence) {
        self.inventory.secrets = secrets;
        self.assessment = self.inventory.assess(self.at);
    }
}

/// Puts `old`'s rows in place of `fresh` when `fresh` could not be listed and `old` was, and
/// says why `fresh` could not be.
fn keep<T: Clone>(fresh: &mut KindRead<T>, old: &KindRead<T>) -> Option<ReadGap> {
    match fresh {
        KindRead::Unreadable(gap) if old.is_listed() => {
            let gap = gap.clone();
            *fresh = old.clone();
            Some(gap)
        }
        _ => None,
    }
}

/// What the screen is in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// The first read has not finished.
    Loading,
    /// The cluster is not connected and nothing was read before.
    Disconnected,
    /// The cluster refused the screen's pin before anything was read.
    Refused(Refused),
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
    /// Why the latest read was refused on the screen's pin, when it was.
    pub refused: Option<Refused>,
    /// The target Secrets of the rows shown are being checked.
    pub targets_pending: bool,
    /// Why the latest target checks failed as a whole, when they did.
    pub targets_error: Option<&'a str>,
    /// How far the lists are opened.
    pub opened: &'a Opened,
    pub connected: bool,
    pub now: Timestamp,
    pub scope: &'a OpenScope,
    /// What earlier refreshes behind each store went through.
    pub batches: &'a Batches,
}

/// One kind's count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CountRow {
    pub kind: EsKind,
    pub label: &'static str,
    /// `None` when the kind could not be counted.
    pub total: Option<usize>,
    pub failing: usize,
    /// The number alone (`12, 2 failing`), or why there is none (`No access`).
    pub value: String,
    /// The count as said in one line (`12, 2 failing (out of date)`).
    pub text: String,
    /// The rows counted are from an earlier read: the latest could not list the kind, or nothing
    /// is read from the cluster now.
    pub out_of_date: bool,
    /// The target Secrets of the `ExternalSecret`s counted were not all checked, so some may be
    /// failing uncounted.
    pub targets_unchecked: bool,
}

impl CountRow {
    pub fn description(&self) -> String {
        format!("{}: {}", self.label, self.text)
    }

    fn mark_out_of_date(&mut self) {
        if self.total.is_some() && !self.out_of_date {
            self.out_of_date = true;
            self.text.push_str(" (out of date)");
        }
    }

    pub(super) fn tile(&self) -> Tile {
        Tile {
            kind: self.kind,
            label: self.label,
            description: self.description(),
            value: self.value.clone(),
            tone: Tone::of(
                self.failing,
                self.out_of_date || self.targets_unchecked || self.total.is_none(),
            ),
            out_of_date: self.out_of_date,
            targets_unchecked: self.targets_unchecked,
            coverage: None,
        }
    }
}

/// One failing resource.
#[derive(Debug, Clone, PartialEq)]
pub struct AttentionRow {
    /// The element id: `external-secrets-attention-<kind>/<namespace>/<name>`.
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
    /// For an `ExternalSecret`, while the screen reads: its Refresh.
    pub refresh: Option<RefreshExternalSecret>,
    /// Drawn under the root cause above it.
    pub child: bool,
    /// What fails behind this root cause, when anything does.
    pub group: Option<Group>,
}

/// The rows behind a root cause.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Group {
    pub total: usize,
    /// They are drawn.
    pub open: bool,
    /// Those not drawn though open, beyond the limit.
    pub more: usize,
}

impl Group {
    /// The label of the control that shows or hides the group.
    pub fn toggle_label(self) -> String {
        format!(
            "{} {} ExternalSecret{}",
            if self.open { "Hide" } else { "Show" },
            self.total,
            if self.total == 1 { "" } else { "s" }
        )
    }
}

impl AttentionRow {
    /// The rows behind this root cause that are not drawn.
    #[cfg(any(test, feature = "automation"))]
    pub(super) fn hidden_behind(&self) -> usize {
        self.group
            .map_or(0, |group| if group.open { group.more } else { group.total })
    }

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreStatus {
    Ready,
    NotReady,
    Unknown,
}

impl StoreStatus {
    /// Where a store comes in a list: not ready first, then those that do not say.
    pub(super) fn rank(self) -> u8 {
        match self {
            Self::NotReady => 0,
            Self::Unknown => 1,
            Self::Ready => 2,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Ready => "Ready",
            Self::NotReady => "Not ready",
            Self::Unknown => "Unknown",
        }
    }
}

/// One store and how many `ExternalSecret`s read through it.
#[derive(Debug, Clone, PartialEq)]
pub struct StoreRow {
    /// The element id: `external-secrets-store-<kind>/<namespace>/<name>`.
    pub id: String,
    pub kind: EsKind,
    pub name: String,
    pub namespace: Option<String>,
    /// The backend (`vault`), or [`NO_VALUE`].
    pub provider: String,
    /// `None` when the `ExternalSecret`s could not be listed.
    pub readers: Option<usize>,
    /// `Ready`, `Not ready` or `Unknown`.
    pub ready: StoreStatus,
    /// How long it has not been ready (`5m`), where the operator says.
    pub not_ready_for: Option<String>,
    pub open: OpenObject,
    /// While the screen reads and something behind the store fails or is stale: what the next
    /// refresh takes, and the refresh.
    pub refresh: Option<(Takes, RefreshExternalSecretsBehindStore)>,
}

/// How many of those failing or stale behind a store its next refresh takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Takes {
    pub next: usize,
    pub of: usize,
}

impl Takes {
    fn is_part(self) -> bool {
        self.next < self.of
    }

    /// The button: `Refresh 3…`, or `Refresh Next 50 of 150…`.
    pub fn label(self) -> String {
        let Takes { next, of } = self;
        if self.is_part() {
            format!("Refresh Next {next} of {of}…")
        } else {
            format!("Refresh {of}…")
        }
    }

    fn description(self) -> String {
        let Takes { next, of } = self;
        if self.is_part() {
            format!("Refresh the next {next} of {of} failing or stale ExternalSecrets")
        } else {
            format!("Refresh the {of} failing or stale ExternalSecrets")
        }
    }
}

impl StoreRow {
    pub fn description(&self) -> String {
        let readers = match self.readers {
            Some(readers) => format!("read by {readers} ExternalSecrets"),
            None => "read by an unknown number of ExternalSecrets".to_owned(),
        };
        format!(
            "{} {}, {}, {}, {readers}",
            self.kind.kind(),
            self.name,
            self.provider,
            self.status_text().to_lowercase(),
        )
    }

    /// The Status cell: `Not ready 5m`.
    pub fn status_text(&self) -> String {
        match &self.not_ready_for {
            Some(age) => format!("{} {age}", self.ready.label()),
            None => self.ready.label().to_owned(),
        }
    }

    pub(super) fn status_cell(&self, column: Column, theme: &Theme) -> Div {
        cell(column, self.status_text(), theme).when(self.ready == StoreStatus::NotReady, |el| {
            el.text_color(theme.danger)
        })
    }

    /// The Read by cell.
    pub fn readers_text(&self) -> String {
        self.readers
            .map_or_else(|| UNKNOWN.to_owned(), |n| n.to_string())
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
    /// Root causes beyond those drawn.
    pub attention_more: usize,
    pub stores: Vec<StoreRow>,
    pub stores_more: usize,
    /// What could not be read or checked, said above what needs attention.
    pub notes: Vec<String>,
    /// The kinds the latest read could not list, with nothing read before, and why.
    pub unreadable: Vec<(EsKind, String)>,
}

impl ScreenModel {
    /// What the needs-attention list says when it is empty: the all-clear only when every
    /// served kind was listed, every target checked and the rows are current.
    pub fn empty_text(&self) -> &'static str {
        if self.notes.is_empty() && self.stale.is_none() {
            NOTHING_TO_ATTEND
        } else {
            NOTHING_FOUND
        }
    }

    /// Whether a row offers a refresh.
    fn offers_refresh(&self) -> bool {
        self.attention.iter().any(|row| row.refresh.is_some())
            || self.stores.iter().any(|row| row.refresh.is_some())
    }

    /// Marks every count as from an earlier read.
    fn mark_counts_out_of_date(&mut self) {
        self.counts.iter_mut().for_each(CountRow::mark_out_of_date);
    }

    /// Says that `kinds` are served and have not been read, so nothing is known of them.
    fn add_unread(&mut self, kinds: &[EsKind]) {
        if kinds.is_empty() || !matches!(self.status, Status::Ready | Status::Empty) {
            return;
        }
        self.status = Status::Ready;
        for kind in kinds {
            self.unreadable.push((*kind, NOT_READ_YET.to_owned()));
            self.notes
                .push(format!("{} have not been read yet.", kind_label(*kind)));
        }
    }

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
            unreadable: Vec::new(),
        };
        let Some(loaded) = input.loaded else {
            model.status = match (input.refused, input.connected, input.read_error) {
                (Some(refused), _, _) => Status::Refused(refused),
                (None, false, _) => Status::Disconnected,
                (None, true, Some(why)) => Status::Unreadable(clean(why)),
                (None, true, None) => Status::Loading,
            };
            return model;
        };
        model.status = status_of(loaded);
        model.stale = stale_text(input, loaded);
        if !matches!(model.status, Status::Ready | Status::Empty) {
            return model;
        }
        model.counts = EsKind::ALL
            .into_iter()
            .filter_map(|kind| count_row(kind, loaded))
            .collect();
        if input.refused.is_some() || !input.connected || input.read_error.is_some() {
            model.mark_counts_out_of_date();
        }
        let secrets = |count: &&mut CountRow| count.kind == EsKind::ExternalSecret;
        if let Some(count) = model.counts.iter_mut().find(secrets) {
            count.targets_unchecked = count.total.is_some() && targets_unchecked(loaded, input);
        }
        if model.status == Status::Empty {
            return model;
        }
        let refreshes = input.refused.is_none() && input.connected;
        model.fill_attention(loaded, input, refreshes);
        let mut stores = store_rows(loaded, input, refreshes);
        model.stores_more = stores.len().saturating_sub(input.opened.stores);
        stores.truncate(input.opened.stores);
        model.stores = stores;
        model.unreadable = unreadable(loaded);
        model.notes = notes(&model.unreadable, loaded, input);
        model
    }

    /// The root causes, each followed by what is behind it while its group is open.
    fn fill_attention(&mut self, loaded: &Loaded, input: &Input, refreshes: bool) {
        let groups = grouped(&loaded.assessment.findings);
        self.attention_more = groups.len().saturating_sub(input.opened.attention);
        for (root, behind) in groups.into_iter().take(input.opened.attention) {
            let mut row = attention_row(root, loaded, input, refreshes);
            let limit = input.opened.behind_limit(&row.id);
            let group = (!behind.is_empty()).then(|| Group {
                total: behind.len(),
                open: input.opened.is_open(&row.id, behind.len()),
                more: behind.len().saturating_sub(limit),
            });
            row.group = group;
            self.attention.push(row);
            if group.is_some_and(|group| group.open) {
                self.attention
                    .extend(behind.into_iter().take(limit).map(|finding| AttentionRow {
                        child: true,
                        ..attention_row(finding, loaded, input, refreshes)
                    }));
            }
        }
    }
}

/// The kinds that could not be listed, and why.
fn unreadable(loaded: &Loaded) -> Vec<(EsKind, String)> {
    EsKind::ALL
        .into_iter()
        .filter_map(|kind| match loaded.inventory.read_state(kind) {
            KindRead::Unreadable(gap) => Some((kind, gap_text(&gap))),
            _ => None,
        })
        .collect()
}

fn status_of(loaded: &Loaded) -> Status {
    let inventory = &loaded.inventory;
    let reads: Vec<_> = EsKind::ALL
        .into_iter()
        .map(|kind| inventory.read_state(kind))
        .filter(|read| !matches!(read, KindRead::NotServed))
        .collect();
    let gaps: Vec<&ReadGap> = reads
        .iter()
        .filter_map(|read| match read {
            KindRead::Unreadable(gap) => Some(gap),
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

/// What the screen says when some or all of its data is older than the cluster.
fn stale_text(input: &Input, loaded: &Loaded) -> Option<String> {
    let age = |since: Timestamp| human_duration(input.now.duration_since(since).as_secs());
    let why = if let Some(refused) = input.refused {
        refused.text().to_owned()
    } else if !input.connected {
        "The cluster is not connected.".to_owned()
    } else if let Some(error) = input.read_error {
        format!(
            "The latest read failed: {}.",
            clean(error).trim_end_matches('.')
        )
    } else {
        let since = loaded.kept.values().map(|kept| kept.since).min()?;
        let labels: Vec<&str> = loaded.kept.keys().map(|kind| kind_label(*kind)).collect();
        let gap = loaded
            .kept
            .values()
            .next()
            .map_or_else(String::new, |kept| gap_text(&kept.gap));
        return Some(format!(
            "{} could not be read just now ({gap}); showing what was read {} ago.",
            labels.join(" and "),
            age(since)
        ));
    };
    Some(format!(
        "Showing what was read {} ago. {why}",
        age(loaded.at)
    ))
}

fn gap_text(gap: &ReadGap) -> String {
    match gap {
        ReadGap::Forbidden => "no access".to_owned(),
        ReadGap::TimedOut => "the cluster did not answer in time".to_owned(),
        ReadGap::Failed(text) => clean(text.as_str()),
    }
}

pub(in crate::ui) fn kind_label(kind: EsKind) -> &'static str {
    match kind {
        EsKind::ExternalSecret => "External Secrets",
        EsKind::ClusterExternalSecret => "Cluster External Secrets",
        EsKind::SecretStore => "Secret Stores",
        EsKind::ClusterSecretStore => "Cluster Secret Stores",
    }
}

fn count_row(kind: EsKind, loaded: &Loaded) -> Option<CountRow> {
    let (total, failing, value) = match loaded.assessment.counts.get(&kind)? {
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
    let mut row = CountRow {
        kind,
        label: kind_label(kind),
        total,
        failing,
        text: value.clone(),
        value,
        out_of_date: false,
        targets_unchecked: false,
    };
    if loaded.kept.contains_key(&kind) {
        row.mark_out_of_date();
    }
    Some(row)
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

/// A row's element id. Kind, namespace and name are joined with `/`, which none of them can
/// hold, so two objects never share one; a cluster-scoped object's namespace is empty.
fn row_id(prefix: &str, kind: EsKind, namespace: Option<&str>, name: &str) -> String {
    format!(
        "{prefix}-{}/{}/{name}",
        kind.plural(),
        namespace.unwrap_or_default()
    )
}

fn attention_row(
    finding: &Finding,
    loaded: &Loaded,
    input: &Input,
    refreshes: bool,
) -> AttentionRow {
    let subject = &finding.subject;
    let namespace = subject.namespace.as_deref();
    let mut message = finding
        .failures
        .iter()
        .map(|failure| failure_message(failure, input.now))
        .collect::<Vec<_>>()
        .join(" ");
    // A stale resource's message says when it last synced.
    if !matches!(finding.failures.first(), Some(Failure::Stale(_)))
        && let Some(age) = age_since(finding.since, input.now)
    {
        message.push_str(&format!(" Failing for {age}."));
    }
    if let Some(behind) = &finding.behind {
        message.push_str(&format!(
            " Behind {} {}.",
            behind.kind.kind(),
            clean(&behind.name)
        ));
    }
    // Only an `ExternalSecret` has a last sync of its own.
    let last_synced = (subject.kind == EsKind::ExternalSecret)
        .then(|| {
            loaded
                .inventory
                .external_secrets
                .items()
                .iter()
                .find(|es| Some(es.namespace.as_str()) == namespace && es.name == subject.name)
        })
        .flatten()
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
        refresh: namespace
            .filter(|_| refreshes && subject.kind == EsKind::ExternalSecret)
            .map(|namespace| RefreshExternalSecret {
                namespace: namespace.to_owned(),
                name: subject.name.clone(),
                cluster: Some(input.scope.cluster.clone()),
                server: input.scope.server.clone(),
            }),
        child: false,
        group: None,
    }
}

/// How long ago `since` was, where it is known. A time ahead of `now` (the clocks disagree) is
/// now.
fn age_since(since: Option<Timestamp>, now: Timestamp) -> Option<String> {
    since.map(|since| human_duration(now.duration_since(since).as_secs().max(0)))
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

fn store_rows(loaded: &Loaded, input: &Input, refreshes: bool) -> Vec<StoreRow> {
    let (scope, now) = (input.scope, input.now);
    let inventory = &loaded.inventory;
    // One pass for every store, not one per store.
    let mut behind = if refreshes {
        refresh::by_store(inventory, &loaded.assessment)
    } else {
        BTreeMap::new()
    };
    let mut stores: Vec<&SecretStore> = inventory
        .secret_stores
        .items()
        .iter()
        .chain(inventory.cluster_secret_stores.items())
        .collect();
    stores.sort_by(|a, b| a.key.cmp(&b.key));
    let mut rows: Vec<StoreRow> = stores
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
                    flint_core::external_secrets::Readiness::Ready { .. } => StoreStatus::Ready,
                    flint_core::external_secrets::Readiness::NotReady { .. } => {
                        StoreStatus::NotReady
                    }
                    flint_core::external_secrets::Readiness::Unknown => StoreStatus::Unknown,
                },
                not_ready_for: age_since(store.ready.not_ready_since(), now),
                open: open_object(kind, namespace, &store.key.name, scope),
                refresh: behind.remove(&store.key).map(|targets| {
                    let of = targets.len();
                    let next = input.batches.next(&store.key, targets).targets.len();
                    (Takes { next, of }, refresh_behind(&store.key, scope))
                }),
            }
        })
        .collect();
    // Stable, so stores of one status stay in key order.
    rows.sort_by_key(|row| row.ready.rank());
    rows
}

/// The refresh of everything failing behind the store `key`, on the screen's cluster.
fn refresh_behind(key: &StoreKey, scope: &OpenScope) -> RefreshExternalSecretsBehindStore {
    RefreshExternalSecretsBehindStore {
        kind: key.kind().kind().to_owned(),
        namespace: key.namespace().map(str::to_owned),
        name: key.name.clone(),
        cluster: Some(scope.cluster.clone()),
        server: scope.server.clone(),
    }
}

/// The store a refresh names, as the screen keys it.
pub(in crate::ui) fn store_key(
    kind: &str,
    namespace: Option<&str>,
    name: &str,
) -> Option<StoreKey> {
    let scope = match (kind, namespace) {
        ("SecretStore", Some(namespace)) => StoreScope::Namespaced(namespace.to_owned()),
        ("ClusterSecretStore", None) => StoreScope::Cluster,
        _ => return None,
    };
    Some(StoreKey {
        scope,
        name: name.to_owned(),
    })
}

/// How many `ExternalSecret`s read through `key`; `None` when they could not be listed.
fn readers(key: &StoreKey, inventory: &Inventory) -> Option<usize> {
    inventory.external_secrets.is_listed().then(|| {
        inventory
            .external_secrets
            .items()
            .iter()
            .filter(|es| es.stores.contains(key))
            .count()
    })
}

/// How many target Secrets were never asked about; one checked again keeps its last answer
/// meanwhile.
fn unanswered(loaded: &Loaded) -> usize {
    let asked: BTreeSet<(&str, &str)> = loaded
        .assessment
        .targets_unchecked
        .iter()
        .map(|target| (target.namespace.as_str(), target.secret.as_str()))
        .collect();
    targets_to_check(&loaded.inventory.external_secrets)
        .into_iter()
        .filter(|(namespace, name)| {
            loaded.inventory.secrets.exists(namespace, name).is_none()
                && !asked.contains(&(namespace.as_str(), name.as_str()))
        })
        .count()
}

/// Whether some target Secret was not checked, or the latest checks failed: what [`notes`] says.
fn targets_unchecked(loaded: &Loaded, input: &Input) -> bool {
    input.targets_error.is_some()
        || !loaded.assessment.targets_unchecked.is_empty()
        || unanswered(loaded) > 0
}

fn notes(unreadable: &[(EsKind, String)], loaded: &Loaded, input: &Input) -> Vec<String> {
    let mut notes: Vec<String> = unreadable
        .iter()
        .map(|(kind, why)| {
            format!(
                "{} could not be read: {}.",
                kind_label(*kind),
                why.trim_end_matches('.')
            )
        })
        .collect();
    let unchecked = loaded.assessment.targets_unchecked.len();
    let unanswered = unanswered(loaded);
    if let Some(why) = input.targets_error {
        notes.push(format!(
            "Target Secrets could not be checked: {}.",
            clean(why).trim_end_matches('.')
        ));
    } else if unanswered > 0 && input.targets_pending {
        notes.push(CHECKING_TARGETS.to_owned());
    } else if unanswered > 0 {
        notes.push(format!(
            "{unanswered} target Secret{} not checked yet.",
            if unanswered == 1 { " is" } else { "s are" },
        ));
    }
    if unchecked > 0 {
        notes.push(format!(
            "{unchecked} target Secret{} could not be checked, so {} not judged missing.",
            if unchecked == 1 { "" } else { "s" },
            if unchecked == 1 { "it is" } else { "they are" },
        ));
    }
    notes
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

/// A read's answer, on any executor.
pub(in crate::ui) type Answer<T> = Pin<Box<dyn Future<Output = Result<T, PinnedReadError>>>>;

/// How the screen reads its cluster. [`CoreReads`] in the app; tests hand in their own.
pub(in crate::ui) trait Reads {
    /// The lists of `kinds`, with no target Secret checked.
    fn kinds(&self, kinds: EsoKinds) -> Answer<Inventory>;
    /// Whether each target Secret (namespace and name) exists.
    fn targets(&self, targets: BTreeSet<(String, String)>) -> Answer<SecretPresence>;
}

/// Reads through the core, pinned to the definition the screen opened on.
struct CoreReads {
    core: CoreHandle,
    cluster: ClusterId,
    pin: ReadPin,
}

impl Reads for CoreReads {
    fn kinds(&self, kinds: EsoKinds) -> Answer<Inventory> {
        Box::pin(self.core.external_secrets(&self.cluster, &self.pin, kinds))
    }

    fn targets(&self, targets: BTreeSet<(String, String)>) -> Answer<SecretPresence> {
        Box::pin(
            self.core
                .external_secret_targets(&self.cluster, &self.pin, targets),
        )
    }
}

/// Reads through `core`, pinned to `pin`: what a member of a cluster set is read through, on the
/// server the set admitted it on.
pub(in crate::ui) fn core_reads(
    core: CoreHandle,
    cluster: ClusterId,
    pin: ReadPin,
) -> Rc<dyn Reads> {
    Rc::new(CoreReads { core, cluster, pin })
}

/// What the read loop does after a list read.
enum Next {
    /// Check these target Secrets.
    Targets(BTreeSet<(String, String)>),
    /// Wait for the next read.
    Wait,
    /// Read no more.
    Stop,
}

/// The screen for one cluster.
pub struct ExternalSecretsView {
    /// `None` reads nothing (tests hand it what was read: [`Self::apply`]).
    reads: Option<Rc<dyn Reads>>,
    scope: OpenScope,
    /// What every read is pinned to, and a refresh from the screen reviewed on. `None` reads
    /// nothing and refreshes nothing.
    pin: Option<ReadPin>,
    /// The slot the screen opened on, and a guard on that connection: a refresh needs both
    /// ([`Self::bind_refresh`]). `None` refreshes nothing.
    refresh_on: Option<(SlotBinding, ConnectionGuard)>,
    /// Why nothing may be changed on the cluster now (it is protected, say): the refreshes stay
    /// in place, off.
    read_only: Option<String>,
    /// The stores being refreshed in batches.
    batches: Batches,
    kinds: EsoKinds,
    loaded: Option<Loaded>,
    read_error: Option<String>,
    refused: Option<Refused>,
    targets_pending: bool,
    targets_error: Option<String>,
    /// How far the person has opened the lists.
    opened: Opened,
    /// The root causes drawn open while few were behind them: they stay open as more fail.
    held_open: BTreeSet<String>,
    /// A disconnect happened since the lists were last read: every row is from before it.
    lists_outdated: bool,
    /// A disconnect happened since the target Secrets were last checked.
    targets_outdated: bool,
    /// Discovery added a kind the rows were not read for: read again at once.
    kinds_added: bool,
    connected: bool,
    /// The main area shows the screen (not Home, a set or Settings over it).
    shown: bool,
    focus: FocusHandle,
    scroll: ScrollHandle,
    /// The rows and their buttons, for Up and Down to scroll to.
    blocks: RevealBlocks,
    /// The read loop; dropping it stops the read in flight.
    _reads: Task<()>,
    /// Draws again as the ages shown grow old.
    _ages: Task<()>,
}

impl ExternalSecretsView {
    /// The screen of `cluster`, reading through `core` pinned to `pin`, the definition it opens
    /// on.
    pub fn new(
        core: CoreHandle,
        cluster: ClusterId,
        pin: ReadPin,
        kinds: EsoKinds,
        connected: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let server = pin.server.clone();
        let reads = Rc::new(CoreReads {
            core,
            cluster: cluster.clone(),
            pin: pin.clone(),
        });
        let mut view = Self::with_reads(Some(reads), cluster, server, kinds, connected, cx);
        view.pin = Some(pin);
        view
    }

    /// A screen reading through `reads`, or reading nothing.
    pub(in crate::ui) fn with_reads(
        reads: Option<Rc<dyn Reads>>,
        cluster: ClusterId,
        server: Option<String>,
        kinds: EsoKinds,
        connected: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut view = ExternalSecretsView {
            reads,
            scope: OpenScope { cluster, server },
            pin: None,
            refresh_on: None,
            read_only: None,
            batches: Batches::default(),
            kinds,
            loaded: None,
            read_error: None,
            refused: None,
            targets_pending: false,
            targets_error: None,
            opened: Opened::default(),
            held_open: BTreeSet::new(),
            lists_outdated: false,
            targets_outdated: false,
            kinds_added: false,
            connected,
            shown: true,
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            blocks: RevealBlocks::default(),
            _reads: Task::ready(()),
            _ages: Task::ready(()),
        };
        view.restart(cx);
        view
    }

    /// Whether reads run: shown, connected, and not refused for good.
    fn reading(&self) -> bool {
        self.reads.is_some()
            && self.connected
            && self.shown
            && self.refused != Some(Refused::Changed)
    }

    /// Starts reading (at once) or stops, as [`Self::reading`] says. Stopping drops the read in
    /// flight, so nothing it would have answered lands.
    fn restart(&mut self, cx: &mut Context<Self>) {
        if self.reading() {
            self._reads = self.read_loop(cx);
        } else {
            self._reads = Task::ready(());
            self.targets_pending = false;
        }
        self._ages = if self.shown {
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(AGE_EVERY).await;
                    if this.update(cx, |_, cx| cx.notify()).is_err() {
                        return;
                    }
                }
            })
        } else {
            Task::ready(())
        };
    }

    /// Reads the lists now, then checks their target Secrets, then again every
    /// [`READ_EVERY`].
    fn read_loop(&self, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                let Ok(Some((reads, kinds))) = this.update(cx, |view, _| {
                    view.reads.clone().map(|reads| (reads, view.kinds.clone()))
                }) else {
                    return;
                };
                let listed = reads.kinds(kinds).await;
                let Ok(next) =
                    this.update(cx, |view, cx| view.take_lists(listed, Timestamp::now(), cx))
                else {
                    return;
                };
                match next {
                    Next::Stop => return,
                    Next::Wait => {}
                    Next::Targets(targets) => {
                        let checked = reads.targets(targets).await;
                        match this.update(cx, |view, cx| view.take_targets(checked, cx)) {
                            Ok(Next::Stop) | Err(_) => return,
                            Ok(_) => {}
                        }
                    }
                }
                cx.background_executor().timer(READ_EVERY).await;
            }
        })
    }

    /// The lists the loop read at `now`. Until their target Secrets are checked again, those
    /// keep what the read before found.
    fn take_lists(
        &mut self,
        result: Result<Inventory, PinnedReadError>,
        now: Timestamp,
        cx: &mut Context<Self>,
    ) -> Next {
        if !self.connected {
            return Next::Stop;
        }
        let targets = result
            .as_ref()
            .ok()
            .filter(|inventory| inventory.external_secrets.is_listed())
            .map(|inventory| targets_to_check(&inventory.external_secrets));
        let before = self
            .loaded
            .as_ref()
            .map(|loaded| loaded.inventory.secrets.clone());
        self.land(result, now, cx);
        if self.refused == Some(Refused::Changed) {
            return Next::Stop;
        }
        let next = match targets {
            Some(targets) if !targets.is_empty() => {
                if let (Some(loaded), Some(before)) = (&mut self.loaded, before) {
                    loaded.set_secrets(before);
                }
                self.targets_pending = true;
                Next::Targets(targets)
            }
            _ => Next::Wait,
        };
        self.hold_open();
        next
    }

    /// What the target checks found.
    fn take_targets(
        &mut self,
        result: Result<SecretPresence, PinnedReadError>,
        cx: &mut Context<Self>,
    ) -> Next {
        self.targets_pending = false;
        match result {
            Ok(secrets) => {
                self.targets_error = None;
                if let Some(loaded) = &mut self.loaded {
                    loaded.set_secrets(secrets);
                    self.targets_outdated = false;
                }
                self.hold_open();
            }
            Err(PinnedReadError::Failed(why)) => self.targets_error = Some(why),
            Err(refused) => self.refuse_or_fail(refused),
        }
        cx.notify();
        if self.refused == Some(Refused::Changed) {
            Next::Stop
        } else {
            Next::Wait
        }
    }

    /// What the cluster answered at `now`. A failed read keeps what was read before, which then
    /// shows as out of date, and so does a kind the read could not list. Nothing lands while the
    /// cluster is not connected.
    #[cfg(test)]
    pub fn apply(
        &mut self,
        result: Result<Inventory, PinnedReadError>,
        now: Timestamp,
        cx: &mut Context<Self>,
    ) {
        self.land(result, now, cx);
        self.hold_open();
    }

    /// [`Self::apply`], before the groups it shows open are held.
    fn land(
        &mut self,
        result: Result<Inventory, PinnedReadError>,
        now: Timestamp,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(_) if !self.connected => return,
            Ok(inventory) => {
                let loaded = Loaded::merge(self.loaded.as_ref(), inventory, now);
                let targets = targets_to_check(&loaded.inventory.external_secrets);
                // Nothing left to check, so an earlier check's failure says nothing now.
                if targets.is_empty() {
                    self.targets_error = None;
                }
                let checked = targets.iter().all(|(namespace, name)| {
                    loaded.inventory.secrets.exists(namespace, name).is_some()
                });
                self.lists_outdated = false;
                // Answers kept with an old list were not asked for again.
                if checked && !loaded.kept.contains_key(&EsKind::ExternalSecret) {
                    self.targets_outdated = false;
                }
                self.loaded = Some(loaded);
                self.read_error = None;
                self.refused = None;
            }
            Err(error) => self.refuse_or_fail(error),
        }
        cx.notify();
    }

    /// Keeps open the groups small enough to be shown open now, and forgets those whose root
    /// cause has nothing behind it any more.
    fn hold_open(&mut self) {
        let Some(loaded) = &self.loaded else {
            return;
        };
        let mut held = BTreeSet::new();
        for (root, behind) in grouped(&loaded.assessment.findings) {
            if behind.is_empty() {
                continue;
            }
            let subject = &root.subject;
            let id = row_id(
                "external-secrets-attention",
                subject.kind,
                subject.namespace.as_deref(),
                &subject.name,
            );
            if behind.len() <= OPEN_GROUP_UP_TO || self.held_open.contains(&id) {
                held.insert(id);
            }
        }
        self.held_open = held;
    }

    fn refuse_or_fail(&mut self, error: PinnedReadError) {
        match error {
            PinnedReadError::Changed => self.refused = Some(Refused::Changed),
            PinnedReadError::Paused => self.refused = Some(Refused::Paused),
            PinnedReadError::Failed(why) => {
                self.refused = None;
                self.read_error = Some(why);
            }
        }
    }

    /// Whether the cluster is connected. Going away stops the read in flight; coming back reads
    /// at once.
    pub fn set_connected(&mut self, connected: bool, cx: &mut Context<Self>) {
        let kinds_added = std::mem::take(&mut self.kinds_added);
        if self.connected == connected {
            if kinds_added && self.reading() {
                self.restart(cx);
            }
            return;
        }
        if !connected && self.loaded.is_some() {
            self.lists_outdated = true;
            self.targets_outdated = true;
        }
        self.connected = connected;
        self.restart(cx);
        cx.notify();
    }

    /// Whether the main area shows the screen. Hidden, it reads nothing; shown again, it reads
    /// at once.
    pub fn set_shown(&mut self, shown: bool, cx: &mut Context<Self>) {
        if self.shown == shown {
            return;
        }
        self.shown = shown;
        self.restart(cx);
    }

    /// Whether the main area shows the screen.
    #[cfg(test)]
    pub(in crate::ui) fn is_shown(&self) -> bool {
        self.shown
    }

    /// The kinds as discovery serves them now, for the next read (a new preferred version).
    /// A kind added is read at once by the [`Self::set_connected`] that follows.
    pub fn set_kinds(&mut self, kinds: EsoKinds) {
        self.kinds_added |= kinds
            .served()
            .any(|(kind, _)| self.kinds.get(kind).is_none());
        self.kinds = kinds;
    }

    /// Lets the screen offer refreshes, on `slot`, the slot it opened on, while `guard` holds.
    pub(in crate::ui) fn bind_refresh(&mut self, slot: SlotBinding, guard: ConnectionGuard) {
        self.refresh_on = Some((slot, guard));
    }

    /// The cluster, what a refresh from the screen is reviewed on, and the guard on the
    /// connection the screen opened on, while the screen reads on it: none once its pin was
    /// refused, the cluster disconnected, or the screen was not bound ([`Self::bind_refresh`]).
    pub(in crate::ui) fn refresh_pin(&self) -> Option<(&OpenScope, ReadBinding, &ConnectionGuard)> {
        if self.refused.is_some() || !self.connected {
            return None;
        }
        let (slot, guard) = self.refresh_on.as_ref()?;
        let read = ReadBinding {
            pin: self.pin.clone()?,
            slot: *slot,
        };
        Some((&self.scope, read, guard))
    }

    /// The `ExternalSecret` `namespace`/`name` the screen lists as needing attention, as read.
    pub(in crate::ui) fn failing_external_secret(
        &self,
        namespace: &str,
        name: &str,
    ) -> Option<RefreshTarget> {
        let loaded = self.loaded.as_ref()?;
        loaded
            .assessment
            .findings
            .iter()
            .map(|finding| &finding.subject)
            .find(|subject| {
                subject.kind == EsKind::ExternalSecret
                    && subject.namespace.as_deref() == Some(namespace)
                    && subject.name == name
            })
            .map(|subject| RefreshTarget {
                namespace: namespace.to_owned(),
                name: name.to_owned(),
                uid: subject.uid.clone(),
            })
    }

    /// Whether the `ExternalSecret` `target` reads from `store`, as last read.
    pub(in crate::ui) fn reads_from(&self, target: &RefreshTarget, store: &StoreKey) -> bool {
        self.loaded.as_ref().is_some_and(|loaded| {
            let mut listed = loaded.inventory.external_secrets.items().iter();
            listed.any(|es| {
                es.namespace == target.namespace
                    && es.name == target.name
                    && es.stores.contains(store)
            })
        })
    }

    /// What the next refresh behind `store` covers, as last read ([`Batches::next`]).
    pub(in crate::ui) fn behind_store(&self, store: &StoreKey) -> Batch {
        let targets = self.loaded.as_ref().map_or_else(Vec::new, |loaded| {
            refresh::behind_store(&loaded.inventory, &loaded.assessment, store)
        });
        self.batches.next(store, targets)
    }

    /// Whether the screen is of `cluster` at `server`.
    pub(in crate::ui) fn is_on(&self, cluster: &str, server: Option<&str>) -> bool {
        self.scope.cluster == cluster && self.scope.server.as_deref() == server
    }

    /// What became of a refresh behind `store`, for the next one ([`Batches::went_through`]).
    pub(in crate::ui) fn refreshed_behind(
        &mut self,
        store: &StoreKey,
        batch: &Batch,
        results: &[(RefreshTarget, RefreshResult)],
    ) {
        self.batches.went_through(store, batch, results);
    }

    /// Why nothing may be changed on the cluster now, if so. The workspace tells the screen as it
    /// draws, before the screen itself is drawn, so this asks for no frame of its own.
    pub(in crate::ui) fn set_read_only(&mut self, why: Option<String>) {
        self.read_only = why;
    }

    /// Reads again now, as a refresh has just run, if the screen reads.
    pub(in crate::ui) fn read_again(&mut self, cx: &mut Context<Self>) {
        if self.reading() {
            self.restart(cx);
        }
    }

    /// Shows or hides what is behind the root cause `row`.
    pub(in crate::ui) fn toggle_group(&mut self, row: &str, cx: &mut Context<Self>) {
        let open = self
            .model_at(Timestamp::now())
            .attention
            .iter()
            .find(|drawn| drawn.id == row)
            .and_then(|drawn| drawn.group)
            .map(|group| group.open);
        if let Some(open) = open {
            self.opened.groups.insert(row.to_owned(), !open);
            cx.notify();
        }
    }

    /// Draws more of `list` (see [`Opened::more`]).
    pub(in crate::ui) fn show_more(&mut self, list: &str, cx: &mut Context<Self>) {
        self.opened.more(list);
        cx.notify();
    }

    pub fn model_at(&self, now: Timestamp) -> ScreenModel {
        self.model_opened(now, &self.opened)
    }

    /// [`Self::model_at`] with the lists opened as `opened` says: the set screen's own.
    pub(in crate::ui) fn model_opened(&self, now: Timestamp, opened: &Opened) -> ScreenModel {
        let mut opened = opened.clone();
        for id in &self.held_open {
            opened.groups.entry(id.clone()).or_insert(true);
        }
        let mut model = ScreenModel::build(&Input {
            loaded: self.loaded.as_ref(),
            read_error: self.read_error.as_deref(),
            refused: self.refused,
            targets_pending: self.targets_pending,
            targets_error: self.targets_error.as_deref(),
            opened: &opened,
            connected: self.connected,
            now,
            scope: &self.scope,
            batches: &self.batches,
        });
        if let Some(loaded) = &self.loaded {
            if matches!(model.status, Status::Ready | Status::Empty) {
                // Also beside a kind that could not be read earlier, which says so itself.
                if self.lists_outdated {
                    model.mark_counts_out_of_date();
                }
                if self.targets_outdated {
                    let secrets = |count: &&mut CountRow| count.kind == EsKind::ExternalSecret;
                    if let Some(count) = model.counts.iter_mut().find(secrets) {
                        count.mark_out_of_date();
                    }
                }
                if (self.lists_outdated || self.targets_outdated) && model.stale.is_none() {
                    model.stale = Some(NOT_READ_SINCE.to_owned());
                }
            }
            let unread: Vec<EsKind> = self
                .kinds
                .served()
                .map(|(kind, _)| kind)
                .filter(|kind| matches!(loaded.inventory.read_state(*kind), KindRead::NotServed))
                .collect();
            model.add_unread(&unread);
        }
        // A screen without a pin has nothing to review a refresh on.
        if self.pin.is_none() || self.refresh_on.is_none() {
            model
                .attention
                .iter_mut()
                .for_each(|row| row.refresh = None);
            model.stores.iter_mut().for_each(|row| row.refresh = None);
        }
        model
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

fn note(id: &'static str, text: String, color: Hsla) -> impl IntoElement + use<> {
    div()
        .id(id)
        .aria_label(text.clone())
        .text_sm()
        .text_color(color)
        .child(text)
        .test_support()
}

/// A table column. One with a `width` starts at it and shrinks, down to `min`, in a narrow
/// window; one without takes what is left, down to `min` too. The columns that say most (name,
/// status, read by) keep a readable minimum; the others give way first.
#[derive(Clone, Copy)]
pub(super) struct Column {
    label: &'static str,
    width: Option<f32>,
    min: f32,
}

pub(super) const fn column(label: &'static str, width: Option<f32>, min: f32) -> Column {
    Column { label, width, min }
}

pub(super) fn sized(el: Div, column: Column) -> Div {
    el.when_some(column.width, |el, width| el.w(px(width)))
        .when(column.width.is_none(), |el| el.flex_1())
        .min_w(px(column.min))
        .truncate()
}

pub(super) fn cell(column: Column, text: impl Into<SharedString>, theme: &Theme) -> Div {
    sized(div(), column)
        .text_color(theme.foreground)
        .child(text.into())
}

pub(super) fn heading(columns: &[Column], theme: &Theme) -> Div {
    h_flex()
        .w_full()
        .min_w_0()
        .gap_3()
        .px_2()
        .text_xs()
        .text_color(theme.muted_foreground)
        .children(
            columns
                .iter()
                .map(|column| sized(div(), *column).child(column.label)),
        )
}

/// The width of the column of Refresh buttons, at the end of each table.
const REFRESH_WIDTH: f32 = 96.;

/// As [`REFRESH_WIDTH`], for the stores table while a button says it takes only part.
const REFRESH_PART_WIDTH: f32 = 170.;

/// `row` with its Refresh button, or the room for one, `width` wide after it.
fn with_refresh(row: impl IntoElement, refresh: Option<AnyElement>, width: f32) -> Div {
    h_flex()
        .w_full()
        .min_w_0()
        .gap_2()
        .child(div().flex_1().min_w_0().child(row))
        .child(div().flex_none().w(px(width)).children(refresh))
}

/// A row's Refresh button: `label` drawn, `description` read out. Off while `read_only` says why
/// nothing may be changed on the cluster.
fn refresh_button(
    id: String,
    label: String,
    description: String,
    action: impl Action + Clone,
    read_only: Option<&str>,
) -> AnyElement {
    Button::new(SharedString::from(id))
        .label(label)
        .accessibility_label(match read_only {
            Some(why) => format!("{description} Not available: {why}."),
            None => description,
        })
        .ghost()
        .xsmall()
        .disabled(read_only.is_some())
        .when_some(read_only, |el, why| el.tooltip(why.to_owned()))
        .on_click(registry::on_click(action))
        .into_any_element()
}

const ATTENTION_COLUMNS: [Column; 6] = [
    column("Kind", Some(150.), 0.),
    column("Name", None, 40.),
    column("Namespace", Some(140.), 0.),
    column("Type", Some(150.), 70.),
    column("Message", None, 0.),
    column("Last synced", Some(80.), 60.),
];

/// What a section is drawn with: the theme, why its refreshes are off, and the blocks that Up and
/// Down scroll to.
struct Drawing<'a, 'b> {
    theme: &'a Theme,
    read_only: Option<&'a str>,
    reveals: &'a mut Reveals<'b>,
    cx: &'a App,
}

impl Drawing<'_, '_> {
    fn block(&mut self, key: impl Into<SharedString>, child: impl IntoElement) -> Stateful<Div> {
        self.reveals.block(key, child, self.cx)
    }
}

fn attention_section(model: &ScreenModel, on: &mut Drawing<'_, '_>) -> impl IntoElement + use<> {
    let theme = on.theme;
    let body = if model.attention.is_empty() {
        note(
            "external-secrets-attention-empty",
            model.empty_text().to_owned(),
            theme.muted_foreground,
        )
        .into_any_element()
    } else {
        let mut list = v_flex()
            .id("external-secrets-attention")
            .w_full()
            .min_w_0()
            .gap_px()
            .child(with_refresh(
                heading(&ATTENTION_COLUMNS, theme),
                None,
                REFRESH_WIDTH,
            ));
        // The group whose "show more" comes after its last child.
        let mut open_group: Option<(&str, usize)> = None;
        let mut rows = model.attention.iter().peekable();
        while let Some(row) = rows.next() {
            let drawn = attention_row_view(row, on.read_only, theme);
            list = list.child(on.block(row.id.clone(), drawn));
            if let Some(group) = row.group {
                list = list.child(on.block(format!("{}/toggle", row.id), group_toggle(row, group)));
                open_group = (group.open && group.more > 0).then_some((&row.id, group.more));
            }
            if rows.peek().is_none_or(|next| !next.child)
                && let Some((id, more)) = open_group.take()
            {
                let key = format!("{id}/more");
                let drawn = more_rows(key.clone(), id.to_owned(), more, theme);
                list = list.child(on.block(key, drawn));
            }
        }
        if model.attention_more > 0 {
            let key = "external-secrets-attention-more";
            let drawn = more_rows(
                key.to_owned(),
                ATTENTION_LIST.to_owned(),
                model.attention_more,
                theme,
            );
            list = list.child(on.block(key, drawn));
        }
        list.into_any_element()
    };
    section("Needs attention", theme)
        .children(
            model
                .stale
                .clone()
                .map(|text| note("external-secrets-stale", text, theme.warning)),
        )
        .children(
            model
                .notes
                .iter()
                .enumerate()
                .map(|(i, text)| note_numbered(i, text.clone(), theme.muted_foreground)),
        )
        .children(
            on.read_only
                .filter(|_| model.offers_refresh())
                .map(|why| read_only_note(why, theme)),
        )
        .child(body)
}

/// Why the Refresh buttons are off, said once for all of them.
fn read_only_note(why: &str, theme: &Theme) -> impl IntoElement + use<> {
    note(
        "external-secrets-read-only",
        format!("Refresh is off: {why}."),
        theme.muted_foreground,
    )
}

/// Shows or hides what is behind the root cause `row`.
fn group_toggle(row: &AttentionRow, group: Group) -> impl IntoElement + use<> {
    let label = group.toggle_label();
    h_flex().pl_4().child(
        Button::new(SharedString::from(format!("{}/toggle", row.id)))
            .label(label.clone())
            .accessibility_label(format!("{label} behind {} {}", row.kind.kind(), row.name))
            .ghost()
            .xsmall()
            .on_click(registry::on_click(ToggleExternalSecretsGroup {
                row: row.id.clone(),
            })),
    )
}

/// How many rows of `list` are not drawn, and the control that draws more of them.
fn more_rows(id: String, list: String, more: usize, theme: &Theme) -> impl IntoElement + use<> {
    let next = more.min(MAX_ROWS);
    h_flex()
        .gap_2()
        .px_2()
        .child(
            div()
                .id(SharedString::from(id.clone()))
                .aria_label(format!("And {more} more."))
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(format!("And {more} more."))
                .test_support(),
        )
        .child(
            Button::new(SharedString::from(format!("{id}/show")))
                .label(format!("Show {next} More"))
                .ghost()
                .xsmall()
                .on_click(registry::on_click(ShowMoreExternalSecrets { list })),
        )
}

fn attention_row_view(
    row: &AttentionRow,
    read_only: Option<&str>,
    theme: &Theme,
) -> impl IntoElement + use<> {
    let refresh = row.refresh.clone().map(|action| {
        refresh_button(
            format!("{}/refresh", row.id),
            "Refresh…".to_owned(),
            format!(
                "Refresh ExternalSecret {} in {}…",
                row.name,
                row.namespace.as_deref().unwrap_or_default()
            ),
            action,
            read_only,
        )
    });
    with_refresh(attention_row_button(row, theme), refresh, REFRESH_WIDTH)
        .when(row.child, |el| el.pl_4())
}

fn attention_row_button(row: &AttentionRow, theme: &Theme) -> impl IntoElement + use<> {
    let [kind, name, namespace, failure, message, synced] = ATTENTION_COLUMNS;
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
                .child(cell(kind, row.kind.kind(), theme))
                .child(cell(name, row.name.clone(), theme))
                .child(cell(
                    namespace,
                    row.namespace.clone().unwrap_or_else(|| NO_VALUE.to_owned()),
                    theme,
                ))
                .child(cell(failure, row.failure.clone(), theme).text_color(theme.danger))
                .child(cell(message, row.message.clone(), theme).text_color(theme.muted_foreground))
                .child(cell(synced, row.last_synced.clone(), theme)),
        )
        .on_click(registry::on_click(row.open.clone()))
}

const STORE_COLUMNS: [Column; 6] = [
    column("Kind", Some(150.), 0.),
    column("Name", None, 40.),
    column("Namespace", Some(140.), 0.),
    column("Provider", Some(120.), 0.),
    column("Status", Some(115.), 80.),
    column("Read by", Some(110.), 60.),
];

fn stores_section(model: &ScreenModel, on: &mut Drawing<'_, '_>) -> impl IntoElement + use<> {
    let theme = on.theme;
    let body = if model.stores.is_empty() {
        note(
            "external-secrets-stores-empty",
            NO_STORES.to_owned(),
            theme.muted_foreground,
        )
        .into_any_element()
    } else {
        let part = |row: &StoreRow| {
            row.refresh
                .as_ref()
                .is_some_and(|(takes, _)| takes.is_part())
        };
        let width = if model.stores.iter().any(part) {
            REFRESH_PART_WIDTH
        } else {
            REFRESH_WIDTH
        };
        let mut list = v_flex()
            .id("external-secrets-stores")
            .w_full()
            .min_w_0()
            .gap_px()
            .child(with_refresh(heading(&STORE_COLUMNS, theme), None, width));
        for row in &model.stores {
            let drawn = store_row_view(row, on.read_only, width, theme);
            list = list.child(on.block(row.id.clone(), drawn));
        }
        if model.stores_more > 0 {
            let key = "external-secrets-stores-more";
            let drawn = more_rows(
                key.to_owned(),
                STORES_LIST.to_owned(),
                model.stores_more,
                theme,
            );
            list = list.child(on.block(key, drawn));
        }
        list.into_any_element()
    };
    section("Stores", theme).child(body)
}

fn store_row_view(
    row: &StoreRow,
    read_only: Option<&str>,
    width: f32,
    theme: &Theme,
) -> impl IntoElement + use<> {
    let refresh = row.refresh.clone().map(|(takes, action)| {
        refresh_button(
            format!("{}/refresh", row.id),
            takes.label(),
            format!(
                "{} behind {} {}…",
                takes.description(),
                row.kind.kind(),
                row.name
            ),
            action,
            read_only,
        )
    });
    with_refresh(store_row_button(row, theme), refresh, width)
}

fn store_row_button(row: &StoreRow, theme: &Theme) -> impl IntoElement + use<> {
    let [kind, name, namespace, provider, status, readers] = STORE_COLUMNS;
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
                .child(cell(kind, row.kind.kind(), theme))
                .child(cell(name, row.name.clone(), theme))
                .child(cell(
                    namespace,
                    row.namespace.clone().unwrap_or_else(|| NO_VALUE.to_owned()),
                    theme,
                ))
                .child(cell(provider, row.provider.clone(), theme))
                .child(
                    row.status_cell(status, theme)
                        .id(SharedString::from(format!("{}/status", row.id)))
                        .test_support(),
                )
                .child(
                    cell(readers, row.readers_text(), theme)
                        .id(SharedString::from(format!("{}/read-by", row.id)))
                        .test_support(),
                ),
        )
        .on_click(registry::on_click(row.open.clone()))
}

impl Render for ExternalSecretsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let model = self.model_at(Timestamp::now());
        let theme = cx.theme();
        let message = match &model.status {
            Status::Loading => Some((LOADING.to_owned(), theme.muted_foreground)),
            Status::Disconnected => Some((DISCONNECTED.to_owned(), theme.muted_foreground)),
            Status::Refused(refused) => Some((refused.text().to_owned(), theme.warning)),
            Status::Forbidden => Some((FORBIDDEN.to_owned(), theme.danger)),
            Status::Unreadable(why) => Some((
                format!("External Secrets could not be read: {why}."),
                theme.danger,
            )),
            Status::Empty if model.stale.is_some() => {
                Some((WAS_EMPTY.to_owned(), theme.muted_foreground))
            }
            Status::Empty => Some((EMPTY.to_owned(), theme.muted_foreground)),
            Status::Ready => None,
        };
        let mut reveals = Reveals::new(&self.blocks, &self.scroll);
        let read = (model.status == Status::Ready).then(|| {
            let mut on = Drawing {
                theme,
                read_only: self.read_only.as_deref(),
                reveals: &mut reveals,
                cx,
            };
            (
                tiles(
                    "external-secrets-count",
                    model.counts.iter().map(CountRow::tile).collect(),
                    theme,
                ),
                attention_section(&model, &mut on),
                stores_section(&model, &mut on),
            )
        });
        // Up and Down walk the rows and their buttons.
        let screen = link_focus_then(
            v_flex().id("external-secrets"),
            &self.focus,
            reveals.after_move(Rc::new(|_, _| {})),
        )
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
        // With rows, said among the notes under Needs attention.
        .when_some(
            model
                .stale
                .clone()
                .filter(|_| model.status != Status::Ready),
            |el, text| el.child(note("external-secrets-stale", text, theme.warning)),
        )
        .when_some(message, |el, (text, color)| {
            el.child(note("external-secrets-status", text, color))
        })
        .when_some(read, |el, (counts, attention, stores)| {
            el.child(counts).child(attention).child(stores)
        });
        // The ring is outside what scrolls, so it frames the pane at any scroll position.
        div().size_full().min_w_0().relative().child(screen).when(
            self.focus.is_focused(window),
            |el| {
                el.child(
                    super::theme::pane_focus_ring(theme)
                        .id("external-secrets-focus-ring")
                        .test_support(),
                )
            },
        )
    }
}

fn note_numbered(index: usize, text: String, color: Hsla) -> impl IntoElement + use<> {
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
