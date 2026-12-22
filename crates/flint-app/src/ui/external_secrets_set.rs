//! The External Secrets screen of a cluster set (#943, ADR-0023, ADR-0014): one read-only screen
//! with counts, what needs attention and the stores of every member, with a cluster column.
//!
//! Each member that serves the operator's kinds is read by its own [`ExternalSecretsView`], so a
//! member is read exactly as the single-cluster screen reads a cluster: through the core, pinned
//! to the definition and the server the set admitted it on ([`ReadPin`]). A member that is
//! refused, changed or paused is not read at all. [`SetModel`] puts the members' models side by
//! side. A member that has no operator, is still connecting, needs a sign-in, cannot be
//! read or may not list the kinds says so on its own line and adds nothing to the counts, and a
//! count a member could not give says which clusters it covers: no member is ever shown as
//! healthy for want of data.
//!
//! Nothing here reads a Secret's values: the rows are the single-cluster screen's.

// module-tests: external_secrets_set_tests.rs

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::rc::Rc;

use flint_core::ClusterId;
use flint_core::external_secrets::{EsKind, EsoKinds};
use flint_core::handle::ReadPin;
use flint_core::settings::ClusterTag;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, Sizable as _, Theme, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use jiff::Timestamp;

use super::cluster_tag::tag_mark;
use super::external_secrets::{
    AGE_EVERY, AttentionRow, Column, ExternalSecretsView, Group, MAX_ROWS, NO_VALUE, NOTHING_FOUND,
    Opened, Reads, ScreenModel, Status, StoreRow, WAS_EMPTY, cell, column, heading, kind_label,
    sized,
};
use super::external_secrets_rows::{ATTENTION_LIST, STORES_LIST, kind_rank};
use super::external_secrets_tiles::{OUT_OF_DATE, Tile, Tone, tiles};
use super::focus::{RevealBlocks, Reveals, link_focus_then};
use super::registry::{self, ShowMoreExternalSecrets, ToggleExternalSecretsGroup};

pub const NO_MEMBER_COUNTS: &str = "No cluster in this set can show External Secrets yet.";
pub const NOTHING_TO_ATTEND: &str = "Nothing needs attention on the clusters counted.";
pub const NO_STORES: &str = "No secret stores on the clusters counted.";
pub const NO_OPERATOR: &str = "The External Secrets operator is not installed.";
pub const NOT_CONFIRMED: &str = "This cluster's API discovery cannot say whether the External \
                                 Secrets operator is installed.";
pub const FORBIDDEN: &str = "Not allowed to list External Secrets resources.";
pub const LOADING: &str = "Reading External Secrets…";
pub const NOT_CONNECTED: &str = "Not connected.";
pub const EMPTY: &str = "The operator is installed, but there are no ExternalSecrets or secret \
                         stores yet.";

/// How the screen reads one member.
pub(in crate::ui) type MakeReads = Rc<dyn Fn(&ClusterId, &ReadPin) -> Rc<dyn Reads>>;

/// Why a member is not read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Closed {
    /// Discovery proves the cluster does not serve the operator's kinds.
    NoOperator,
    /// Discovery cannot say (a failed refresh, or an incomplete API group).
    NotConfirmed(String),
    /// Not connected yet, or needs a sign-in; the text says which.
    Waiting(String),
    /// Changed, paused, disconnected or left out: nothing is read from it.
    Blocked(String),
}

/// What the workspace knows of a member, for the screen to read it.
#[derive(Debug, Clone)]
pub enum Access {
    /// The member serves the kinds and may be read, on `pin`. `down` says why it is not
    /// connected at the moment, when it is not.
    Readable {
        pin: ReadPin,
        kinds: EsoKinds,
        down: Option<String>,
    },
    Closed(Closed),
}

/// One member of the set, as the workspace hands it over.
#[derive(Debug, Clone)]
pub struct MemberInput {
    pub cluster: ClusterId,
    /// The name on screen.
    pub shown: String,
    /// The cluster's colour tag.
    pub tag: Option<ClusterTag>,
    pub access: Access,
}

/// What a member's line says it is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberState {
    /// Read: its rows are in the counts and lists.
    Counted,
    /// Read, except for the kinds its line names.
    PartlyRead,
    /// Read before, and not (or not in full) since: its rows are in the counts and lists, marked.
    OutOfDate,
    /// The operator is installed and there is nothing in it.
    Empty,
    /// The first read has not finished.
    Loading,
    Forbidden,
    /// Nothing could be read.
    Unreadable,
    NoOperator,
    NotConfirmed,
    /// Connecting, signing in or reconnecting, with nothing read.
    Waiting,
    /// Refused: changed, paused, disconnected or left out.
    Blocked,
}

impl MemberState {
    /// The state as the view tree names it.
    #[cfg(any(test, feature = "automation"))]
    pub fn name(self) -> &'static str {
        match self {
            MemberState::Counted => "counted",
            MemberState::PartlyRead => "partly_read",
            MemberState::OutOfDate => "out_of_date",
            MemberState::Empty => "empty",
            MemberState::Loading => "loading",
            MemberState::Forbidden => "forbidden",
            MemberState::Unreadable => "unreadable",
            MemberState::NoOperator => "no_operator",
            MemberState::NotConfirmed => "not_confirmed",
            MemberState::Waiting => "waiting",
            MemberState::Blocked => "blocked",
        }
    }

    /// Whether the member adds what it was read to the counts and lists. An empty member does:
    /// it counts zero of everything.
    pub fn counts(self) -> bool {
        matches!(
            self,
            MemberState::Counted
                | MemberState::PartlyRead
                | MemberState::OutOfDate
                | MemberState::Empty
        )
    }

    /// Whether everything the member has was read, and is current.
    fn is_current(self) -> bool {
        matches!(self, MemberState::Counted | MemberState::Empty)
    }

    fn label(self) -> &'static str {
        match self {
            MemberState::Counted => "Read",
            MemberState::PartlyRead => "Partly read",
            MemberState::OutOfDate => OUT_OF_DATE,
            MemberState::Empty => "Nothing yet",
            MemberState::Loading => "Reading",
            MemberState::Forbidden => "No access",
            MemberState::Unreadable => "Cannot be read",
            MemberState::NoOperator => "No operator",
            MemberState::NotConfirmed => "Not confirmed",
            MemberState::Waiting => "Not available",
            MemberState::Blocked => "Not read",
        }
    }
}

/// One member's line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberLine {
    /// The element id: `external-secrets-set-member-<index>`.
    pub id: String,
    pub cluster: ClusterId,
    pub shown: String,
    pub tag: Option<ClusterTag>,
    pub state: MemberState,
    /// Stores that are not ready, of those read.
    pub stores_failing: usize,
    /// `ExternalSecret`s and `ClusterExternalSecret`s failing, of those read.
    pub secrets_failing: usize,
    /// What the line says besides its state (why, or how old the data is).
    pub detail: String,
}

impl MemberLine {
    pub fn description(&self) -> String {
        let mut text = format!("{}: {}", self.shown, self.state.label());
        for more in [self.failures().unwrap_or_default(), self.detail.clone()] {
            if !more.is_empty() {
                text.push_str(&format!(". {more}"));
            }
        }
        text
    }

    /// `1 store not ready, 2 External Secrets failing`; `None` when nothing read is failing.
    pub fn failures(&self) -> Option<String> {
        let plural = |n: usize| if n == 1 { "" } else { "s" };
        let stores = (self.stores_failing > 0).then(|| {
            let n = self.stores_failing;
            format!("{n} store{} not ready", plural(n))
        });
        let secrets = (self.secrets_failing > 0).then(|| {
            let n = self.secrets_failing;
            format!("{n} External Secret{} failing", plural(n))
        });
        let parts: Vec<String> = stores.into_iter().chain(secrets).collect();
        (!parts.is_empty()).then(|| parts.join(", "))
    }
}

/// One kind's count across the members.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetCount {
    pub kind: EsKind,
    pub label: &'static str,
    pub failing: usize,
    /// The members the number covers.
    pub covered: usize,
    /// The members of the set.
    pub of: usize,
    /// Members that serve the kind and could not list it.
    pub unreadable: usize,
    /// Members not read at all, or not yet for this kind, though they may have some. One without
    /// the operator has none.
    pub not_read: usize,
    /// As [`CountRow::targets_unchecked`], for some member.
    ///
    /// [`CountRow::targets_unchecked`]: super::external_secrets::CountRow::targets_unchecked
    pub targets_unchecked: bool,
    /// Part of the number is from an earlier read.
    pub out_of_date: bool,
    /// The number alone (`14, 3 failing`, `Cannot be read`).
    pub value: String,
    /// What the number covers, when not every member (`on 2 of 3 clusters`).
    pub coverage: Option<String>,
    /// The count as said in one line (`14, 3 failing on 2 of 3 clusters`).
    pub text: String,
}

impl SetCount {
    pub fn description(&self) -> String {
        format!("{}: {}", self.label, self.text)
    }

    fn tile(&self) -> Tile {
        Tile {
            kind: self.kind,
            label: self.label,
            description: self.description(),
            value: self.value.clone(),
            tone: Tone::of(
                self.failing,
                self.out_of_date || self.targets_unchecked || self.unreadable + self.not_read > 0,
            ),
            out_of_date: self.out_of_date,
            targets_unchecked: self.targets_unchecked,
            coverage: self.coverage.clone(),
        }
    }
}

/// One failing resource of a member.
#[derive(Debug, Clone, PartialEq)]
pub struct SetAttention {
    /// The element id: `external-secrets-set-attention-<index>-<kind>/<namespace>/<name>`.
    pub id: String,
    pub cluster: ClusterId,
    pub shown: String,
    pub tag: Option<ClusterTag>,
    /// The member's rows are from an earlier read.
    pub out_of_date: bool,
    pub row: AttentionRow,
}

impl SetAttention {
    pub fn description(&self) -> String {
        let shown = cluster_text(&self.shown, self.out_of_date);
        format!("{shown}: {}", self.row.description())
    }
}

/// One store of a member.
#[derive(Debug, Clone, PartialEq)]
pub struct SetStore {
    /// The element id: `external-secrets-set-store-<index>-<kind>/<namespace>/<name>`.
    pub id: String,
    pub cluster: ClusterId,
    pub shown: String,
    pub tag: Option<ClusterTag>,
    pub out_of_date: bool,
    pub row: StoreRow,
}

impl SetStore {
    pub fn description(&self) -> String {
        let shown = cluster_text(&self.shown, self.out_of_date);
        format!("{shown}: {}", self.row.description())
    }
}

/// What the model is built from, for one member.
#[derive(Debug, Clone)]
pub struct MemberFacts {
    pub cluster: ClusterId,
    pub shown: String,
    pub tag: Option<ClusterTag>,
    pub source: Source,
}

/// Where a member's part of the model comes from.
#[derive(Debug, Clone)]
pub enum Source {
    /// Not read.
    Closed(Closed),
    /// Read by its own screen, which is `down` for the reason given while the member is not
    /// connected.
    Screen {
        model: ScreenModel,
        down: Option<String>,
    },
}

/// Everything the screen draws.
#[derive(Debug, Clone, PartialEq)]
pub struct SetModel {
    /// Those with the most stores not ready first, then the most failing; the rest in the set's
    /// order.
    pub members: Vec<MemberLine>,
    pub counts: Vec<SetCount>,
    pub attention: Vec<SetAttention>,
    pub attention_more: usize,
    /// The members whose root causes are not all drawn, and how many are not.
    pub attention_left_out: Vec<(String, usize)>,
    pub stores: Vec<SetStore>,
    pub stores_more: usize,
    /// As [`Self::attention_left_out`], for the stores.
    pub stores_left_out: Vec<(String, usize)>,
    /// What could not be read or checked, said above what needs attention.
    pub notes: Vec<String>,
}

impl SetModel {
    /// How many members add what they were read.
    pub fn counted(&self) -> usize {
        self.members.iter().filter(|m| m.state.counts()).count()
    }

    /// What the needs-attention list says when it is empty.
    pub fn empty_text(&self) -> &'static str {
        if self.notes.is_empty() {
            NOTHING_TO_ATTEND
        } else {
            NOTHING_FOUND
        }
    }

    /// The model of `facts`, drawing at most `attention` root causes and `stores` stores.
    pub fn build(facts: &[MemberFacts], attention: usize, stores: usize) -> SetModel {
        let members: Vec<(MemberLine, Option<&ScreenModel>)> = facts
            .iter()
            .enumerate()
            .map(|(index, fact)| {
                let (state, detail) = classify(&fact.source);
                let model = match &fact.source {
                    Source::Screen { model, .. } if state.counts() => Some(model),
                    _ => None,
                };
                let failing = |stores: bool| {
                    model.map_or(0, |model| {
                        let counts = model.counts.iter();
                        counts
                            .filter(|count| (kind_rank(count.kind) == 0) == stores)
                            .map(|count| count.failing)
                            .sum()
                    })
                };
                let line = MemberLine {
                    id: format!("external-secrets-set-member-{index}"),
                    cluster: fact.cluster.clone(),
                    shown: fact.shown.clone(),
                    tag: fact.tag,
                    state,
                    stores_failing: failing(true),
                    secrets_failing: failing(false),
                    detail,
                };
                (line, model)
            })
            .collect();
        let of = members.len();
        let counts = EsKind::ALL
            .into_iter()
            .filter_map(|kind| count_of(kind, &members, of))
            .collect();
        let mut roots = Vec::new();
        let mut rows = Vec::new();
        let mut notes = Vec::new();
        let mut not_read = Vec::new();
        // What each member had already left out of its own model.
        let mut attention_hidden: BTreeMap<usize, usize> = BTreeMap::new();
        let mut stores_hidden: BTreeMap<usize, usize> = BTreeMap::new();
        for (index, (line, model)) in members.iter().enumerate() {
            let Some(model) = model else {
                if line.state != MemberState::NoOperator {
                    not_read.push(line.shown.clone());
                }
                continue;
            };
            let out_of_date = model.stale.is_some();
            attention_hidden.insert(index, model.attention_more);
            stores_hidden.insert(index, model.stores_more);
            let mut fair = Fair::new(index);
            for row in &model.attention {
                let item = SetAttention {
                    id: format!(
                        "external-secrets-set-attention-{index}-{}",
                        row_key(&row.id, "external-secrets-attention-")
                    ),
                    cluster: line.cluster.clone(),
                    shown: line.shown.clone(),
                    tag: line.tag,
                    out_of_date,
                    row: row.clone(),
                };
                if row.child {
                    if let Some((_, group)) = roots.last_mut() {
                        let group: &mut Vec<SetAttention> = group;
                        group.push(item);
                    }
                    continue;
                }
                roots.push((fair.key(kind_rank(row.kind)), vec![item]));
            }
            let mut fair = Fair::new(index);
            rows.extend(model.stores.iter().map(|row| {
                let store = SetStore {
                    id: format!(
                        "external-secrets-set-store-{index}-{}",
                        row_key(&row.id, "external-secrets-store-")
                    ),
                    cluster: line.cluster.clone(),
                    shown: line.shown.clone(),
                    tag: line.tag,
                    out_of_date,
                    row: row.clone(),
                };
                (fair.key(row.ready.rank()), store)
            }));
            if let Some(stale) = &model.stale {
                notes.push(format!("{}: {stale}", line.shown));
            }
            notes.extend(
                model
                    .notes
                    .iter()
                    .map(|note| format!("{}: {note}", line.shown)),
            );
        }
        if !not_read.is_empty() {
            notes.push(format!("Not read: {}.", not_read.join(", ")));
        }
        let roots = fair_cut(roots, attention, &mut attention_hidden);
        let rows = fair_cut(rows, stores, &mut stores_hidden);
        let named = |hidden: &BTreeMap<usize, usize>| {
            hidden
                .iter()
                .filter(|(_, count)| **count > 0)
                .map(|(index, count)| (members[*index].0.shown.clone(), *count))
                .collect::<Vec<_>>()
        };
        let attention_left_out = named(&attention_hidden);
        let stores_left_out = named(&stores_hidden);
        let mut members: Vec<MemberLine> = members.into_iter().map(|(line, _)| line).collect();
        members.sort_by_key(|line| Reverse((line.stores_failing, line.secrets_failing)));
        SetModel {
            counts,
            attention: roots.into_iter().flatten().collect(),
            attention_more: attention_hidden.values().sum(),
            attention_left_out,
            stores: rows,
            stores_more: stores_hidden.values().sum(),
            stores_left_out,
            notes,
            members,
        }
    }
}

/// Where a member's row comes in a set's cut: each member's first before any member's second.
#[derive(Debug, Clone, Copy)]
struct Place {
    later: bool,
    rank: u8,
    ordinal: usize,
    member: usize,
}

/// Places one member's rows, given in its own order.
struct Fair {
    member: usize,
    drawn: bool,
    ordinals: [usize; 3],
}

impl Fair {
    fn new(member: usize) -> Self {
        Fair {
            member,
            drawn: false,
            ordinals: [0; 3],
        }
    }

    /// The place of the member's next row of `rank` (below 3).
    fn key(&mut self, rank: u8) -> Place {
        let ordinal = self.ordinals[usize::from(rank)];
        self.ordinals[usize::from(rank)] += 1;
        Place {
            later: std::mem::replace(&mut self.drawn, true),
            rank,
            ordinal,
            member: self.member,
        }
    }
}

/// The `limit` rows the members share fairly, drawn by rank and then member. Those cut are
/// added to their member's count in `hidden`.
fn fair_cut<T>(
    mut rows: Vec<(Place, T)>,
    limit: usize,
    hidden: &mut BTreeMap<usize, usize>,
) -> Vec<T> {
    rows.sort_by_key(|(at, _)| (at.later, at.rank, at.ordinal, at.member));
    for (at, _) in rows.split_off(limit.min(rows.len())) {
        *hidden.entry(at.member).or_default() += 1;
    }
    rows.sort_by_key(|(at, _)| (at.rank, at.member, at.ordinal));
    rows.into_iter().map(|(_, row)| row).collect()
}

/// "And 12 more: 10 on alpha, 2 on beta."
fn left_out_text(more: usize, left_out: &[(String, usize)]) -> String {
    let named: Vec<String> = left_out
        .iter()
        .map(|(shown, count)| format!("{count} on {shown}"))
        .collect();
    format!("And {more} more: {}.", named.join(", "))
}

fn row_key<'a>(id: &'a str, prefix: &str) -> &'a str {
    id.strip_prefix(prefix).unwrap_or(id)
}

/// What a member is in, and what its line says besides.
fn classify(source: &Source) -> (MemberState, String) {
    match source {
        Source::Closed(Closed::NoOperator) => (MemberState::NoOperator, NO_OPERATOR.to_owned()),
        Source::Closed(Closed::NotConfirmed(why)) => {
            let why = if why.is_empty() { NOT_CONFIRMED } else { why };
            (MemberState::NotConfirmed, why.to_owned())
        }
        Source::Closed(Closed::Waiting(why)) => (MemberState::Waiting, why.clone()),
        Source::Closed(Closed::Blocked(why)) => (MemberState::Blocked, why.clone()),
        Source::Screen { model, down } => match &model.status {
            Status::Loading => match down {
                Some(why) => (MemberState::Waiting, why.clone()),
                None => (MemberState::Loading, LOADING.to_owned()),
            },
            Status::Disconnected => (
                MemberState::Waiting,
                down.clone().unwrap_or_else(|| NOT_CONNECTED.to_owned()),
            ),
            Status::Refused(refused) => (MemberState::Blocked, refused.text().to_owned()),
            Status::Forbidden => (MemberState::Forbidden, FORBIDDEN.to_owned()),
            Status::Unreadable(why) => (
                MemberState::Unreadable,
                format!("External Secrets could not be read: {why}."),
            ),
            Status::Empty => match &model.stale {
                Some(stale) => (MemberState::OutOfDate, format!("{WAS_EMPTY} {stale}")),
                None => (MemberState::Empty, EMPTY.to_owned()),
            },
            Status::Ready if model.unreadable.is_empty() => match &model.stale {
                Some(stale) => (MemberState::OutOfDate, stale.clone()),
                None => (MemberState::Counted, String::new()),
            },
            Status::Ready => (MemberState::PartlyRead, partly_read(model)),
        },
    }
}

/// Which kinds a member could not list and why, and how old the rest is.
fn partly_read(model: &ScreenModel) -> String {
    let kinds: Vec<String> = model
        .unreadable
        .iter()
        .map(|(kind, why)| format!("{}: {why}", kind_label(*kind)))
        .collect();
    let mut detail = format!("{}.", kinds.join("; "));
    if let Some(stale) = &model.stale {
        detail.push(' ');
        detail.push_str(stale);
    }
    detail
}

/// One kind's count over the members that were read. Members that were not, or that serve other
/// kinds only, are not in the number, and the text says how many are.
fn count_of(
    kind: EsKind,
    members: &[(MemberLine, Option<&ScreenModel>)],
    of: usize,
) -> Option<SetCount> {
    let (mut total, mut failing, mut covered) = (0usize, 0usize, 0usize);
    let (mut unreadable, mut out_of_date, mut seen) = (0usize, false, false);
    let (mut not_read, mut targets_unchecked) = (0usize, false);
    for (line, model) in members {
        let Some(model) = model else {
            not_read += usize::from(line.state != MemberState::NoOperator);
            continue;
        };
        let Some(row) = model.counts.iter().find(|row| row.kind == kind) else {
            // Served, and not read yet: a kind the member does not serve is not named.
            if model.unreadable.iter().any(|(unread, _)| *unread == kind) {
                not_read += 1;
                seen = true;
            }
            continue;
        };
        targets_unchecked |= row.targets_unchecked;
        seen = true;
        match row.total {
            Some(count) => {
                covered += 1;
                total += count;
                failing += row.failing;
                out_of_date |= row.out_of_date;
            }
            None => unreadable += 1,
        }
    }
    if !seen {
        return None;
    }
    let value = if covered == 0 && unreadable == 0 {
        "Not read yet".to_owned()
    } else if covered == 0 {
        "Cannot be read".to_owned()
    } else if failing == 0 {
        total.to_string()
    } else {
        format!("{total}, {failing} failing")
    };
    // A member that cannot list the kind, or was not read, is not covered, so it is always named
    // with the coverage.
    let coverage = (covered < of && covered > 0).then(|| {
        let mut text = format!("on {covered} of {of} clusters");
        for (count, why) in [(unreadable, "cannot be read"), (not_read, "not read")] {
            if count > 0 {
                let plural = if count == 1 { "" } else { "s" };
                text.push_str(&format!("; {count} cluster{plural} {why}"));
            }
        }
        text
    });
    let mut text = cluster_text(&value, out_of_date);
    if let Some(coverage) = &coverage {
        text.push(' ');
        text.push_str(coverage);
    }
    Some(SetCount {
        kind,
        label: kind_label(kind),
        failing,
        covered,
        of,
        unreadable,
        not_read,
        targets_unchecked,
        out_of_date,
        value,
        coverage,
        text,
    })
}

/// One member: what the workspace said of it, and the screen reading it.
struct Member {
    cluster: ClusterId,
    shown: String,
    tag: Option<ClusterTag>,
    access: MemberAccess,
    /// Redraws the screen as the member's own screen changes.
    _watch: Option<Subscription>,
}

enum MemberAccess {
    Closed(Closed),
    Reading {
        pin: ReadPin,
        down: Option<String>,
        view: Entity<ExternalSecretsView>,
    },
}

/// The screen of a cluster set.
pub struct ExternalSecretsSetView {
    label: String,
    make_reads: Option<MakeReads>,
    members: Vec<Member>,
    /// The main area shows the screen (not Home or Settings over it).
    shown: bool,
    focus: FocusHandle,
    scroll: ScrollHandle,
    /// How far the person has opened the lists.
    opened: Opened,
    /// As `opened`, for what is behind each member's root causes.
    groups: BTreeMap<ClusterId, Opened>,
    /// The rows, for Up and Down to scroll to.
    blocks: RevealBlocks,
    /// Draws again as the ages shown grow old.
    _ages: Task<()>,
}

impl ExternalSecretsSetView {
    /// The screen of the set `label`, reading each member through `make_reads` (nothing when
    /// `None`: tests hand the members what was read).
    pub(in crate::ui) fn new(
        label: String,
        make_reads: Option<MakeReads>,
        cx: &mut Context<Self>,
    ) -> Self {
        let ages = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(AGE_EVERY).await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    return;
                }
            }
        });
        ExternalSecretsSetView {
            label,
            make_reads,
            members: Vec::new(),
            shown: true,
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            opened: Opened::default(),
            groups: BTreeMap::new(),
            blocks: RevealBlocks::default(),
            _ages: ages,
        }
    }

    /// Takes what the workspace knows of each member now. A member read on the same definition
    /// and server keeps its screen, and with it what it read; one on another, or one that is no
    /// longer readable, loses it.
    pub(in crate::ui) fn set_members(&mut self, inputs: Vec<MemberInput>, cx: &mut Context<Self>) {
        let mut old = std::mem::take(&mut self.members);
        for input in inputs {
            let before = old
                .iter()
                .position(|member| member.cluster == input.cluster)
                .map(|at| old.swap_remove(at));
            let member = match input.access {
                Access::Closed(why) => Member {
                    cluster: input.cluster,
                    shown: input.shown,
                    tag: input.tag,
                    access: MemberAccess::Closed(why),
                    _watch: None,
                },
                Access::Readable { pin, kinds, down } => {
                    let named = (input.cluster, input.shown, input.tag);
                    self.reading(named, (pin, kinds, down), before, cx)
                }
            };
            self.members.push(member);
        }
        cx.notify();
    }

    fn reading(
        &self,
        (cluster, shown, tag): (ClusterId, String, Option<ClusterTag>),
        (pin, kinds, down): (ReadPin, EsoKinds, Option<String>),
        before: Option<Member>,
        cx: &mut Context<Self>,
    ) -> Member {
        let connected = down.is_none();
        if let Some(Member {
            access: MemberAccess::Reading { pin: was, view, .. },
            _watch,
            ..
        }) = before
            && was == pin
        {
            view.update(cx, |view, cx| {
                view.set_kinds(kinds);
                view.set_connected(connected, cx);
            });
            return Member {
                cluster,
                shown,
                tag,
                access: MemberAccess::Reading { pin, down, view },
                _watch,
            };
        }
        let reads = self.make_reads.as_ref().map(|make| make(&cluster, &pin));
        let (name, server, shown_now) = (cluster.clone(), pin.server.clone(), self.shown);
        let view =
            cx.new(|cx| ExternalSecretsView::with_reads(reads, name, server, kinds, connected, cx));
        if !shown_now {
            view.update(cx, |view, cx| view.set_shown(false, cx));
        }
        let watch = cx.observe(&view, |_, _, cx| cx.notify());
        Member {
            cluster,
            shown,
            tag,
            access: MemberAccess::Reading { pin, down, view },
            _watch: Some(watch),
        }
    }

    /// Whether the main area shows the screen. Hidden, no member is read; shown again, each reads
    /// at once.
    pub fn set_shown(&mut self, shown: bool, cx: &mut Context<Self>) {
        if self.shown == shown {
            return;
        }
        self.shown = shown;
        for member in &self.members {
            if let MemberAccess::Reading { view, .. } = &member.access {
                view.update(cx, |view, cx| view.set_shown(shown, cx));
            }
        }
    }

    /// The screen that reads `cluster`, while it does.
    #[cfg(test)]
    pub(in crate::ui) fn member_view(&self, cluster: &str) -> Option<Entity<ExternalSecretsView>> {
        self.members.iter().find_map(|member| match &member.access {
            MemberAccess::Reading { view, .. } if member.cluster == cluster => Some(view.clone()),
            _ => None,
        })
    }

    /// Shows or hides what is behind the root cause drawn as `row`.
    pub(in crate::ui) fn toggle_group(&mut self, row: &str, cx: &mut Context<Self>) {
        let model = self.model_at(Timestamp::now(), cx);
        let Some(drawn) = model.attention.iter().find(|drawn| drawn.id == row) else {
            return;
        };
        if let Some(group) = drawn.row.group {
            let member = self.groups.entry(drawn.cluster.clone()).or_default();
            member.groups.insert(drawn.row.id.clone(), !group.open);
            cx.notify();
        }
    }

    /// Draws more of `list` (see [`Opened::more`]); a root cause is named by its row here.
    pub(in crate::ui) fn show_more(&mut self, list: &str, cx: &mut Context<Self>) {
        if matches!(list, ATTENTION_LIST | STORES_LIST) {
            self.opened.more(list);
        } else {
            let model = self.model_at(Timestamp::now(), cx);
            if let Some(drawn) = model.attention.iter().find(|drawn| drawn.id == list) {
                let member = self.groups.entry(drawn.cluster.clone()).or_default();
                member.more(&drawn.row.id);
            }
        }
        cx.notify();
    }

    pub fn model_at(&self, now: Timestamp, cx: &App) -> SetModel {
        let facts: Vec<MemberFacts> = self
            .members
            .iter()
            .map(|member| MemberFacts {
                cluster: member.cluster.clone(),
                shown: member.shown.clone(),
                tag: member.tag,
                source: match &member.access {
                    MemberAccess::Closed(why) => Source::Closed(why.clone()),
                    MemberAccess::Reading { view, down, .. } => {
                        // No member can draw more than the whole set does.
                        let mut opened = self
                            .groups
                            .get(&member.cluster)
                            .cloned()
                            .unwrap_or_default();
                        opened.attention = self.opened.attention;
                        opened.stores = self.opened.stores;
                        Source::Screen {
                            model: view.read(cx).model_opened(now, &opened),
                            down: down.clone(),
                        }
                    }
                },
            })
            .collect();
        SetModel::build(&facts, self.opened.attention, self.opened.stores)
    }
}

impl Focusable for ExternalSecretsSetView {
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

fn note(id: impl Into<ElementId>, text: String, color: Hsla) -> impl IntoElement {
    div()
        .id(id)
        .aria_label(text.clone())
        .text_sm()
        .text_color(color)
        .child(text)
        .test_support()
}

/// `shown`, saying so when it is out of date.
fn cluster_text(shown: &str, out_of_date: bool) -> String {
    if out_of_date {
        format!("{shown} (out of date)")
    } else {
        shown.to_owned()
    }
}

/// The Cluster cell of `row`: the member's colour tag and name, and that its rows are out of
/// date, which a long name does not push out.
fn cluster_cell(
    row: &str,
    shown: &str,
    tag: Option<ClusterTag>,
    out_of_date: bool,
    theme: &Theme,
) -> impl IntoElement + use<> {
    sized(h_flex(), CLUSTER_COLUMN)
        .gap_1()
        .when_some(tag, |el, tag| el.child(member_tag(row, tag, theme)))
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_color(theme.foreground)
                .child(shown.to_owned()),
        )
        .when(out_of_date, |el| {
            el.child(
                div()
                    .id(SharedString::from(format!("{row}/out-of-date")))
                    .aria_label(OUT_OF_DATE)
                    .flex_none()
                    .text_color(theme.warning)
                    .child(OUT_OF_DATE)
                    .test_support(),
            )
        })
        .id(SharedString::from(format!("{row}/cluster")))
        .test_support()
}

/// A member's colour tag on the line or row `id`.
fn member_tag(id: &str, tag: ClusterTag, theme: &Theme) -> impl IntoElement + use<> {
    tag_mark(SharedString::from(format!("{id}/tag")), tag, theme)
}

fn members_section(model: &SetModel, theme: &Theme) -> impl IntoElement {
    section("Clusters", theme).child(
        v_flex()
            .id("external-secrets-set-members")
            .w_full()
            .min_w_0()
            .gap_px()
            .children(model.members.iter().map(|line| {
                h_flex()
                    .id(SharedString::from(line.id.clone()))
                    .aria_label(line.description())
                    .w_full()
                    .min_w_0()
                    .gap_3()
                    .px_2()
                    .text_xs()
                    .child(
                        h_flex()
                            .w(px(180.))
                            .flex_none()
                            .gap_1()
                            .when_some(line.tag, |el, tag| {
                                el.child(member_tag(&line.id, tag, theme))
                            })
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(theme.foreground)
                                    .child(line.shown.clone()),
                            ),
                    )
                    .child(
                        div()
                            .w(px(110.))
                            .flex_none()
                            .text_color(if line.state.is_current() {
                                theme.foreground
                            } else {
                                theme.warning
                            })
                            .child(line.state.label()),
                    )
                    .children(
                        line.failures().map(|failures| {
                            div().flex_none().text_color(theme.danger).child(failures)
                        }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(theme.muted_foreground)
                            .child(line.detail.clone()),
                    )
                    .test_support()
            })),
    )
}

/// Wide enough, at its narrowest, for a colour tag and "Out of date".
const CLUSTER_COLUMN: Column = column("Cluster", Some(170.), 90.);

const ATTENTION_COLUMNS: [Column; 7] = [
    CLUSTER_COLUMN,
    column("Kind", Some(150.), 0.),
    column("Name", None, 40.),
    column("Namespace", Some(130.), 0.),
    column("Type", Some(140.), 70.),
    column("Message", None, 0.),
    column("Last synced", Some(80.), 60.),
];

fn attention_section(
    model: &SetModel,
    theme: &Theme,
    reveals: &mut Reveals<'_>,
    cx: &App,
) -> impl IntoElement + use<> {
    let body = if model.attention.is_empty() {
        note(
            "external-secrets-set-attention-empty",
            model.empty_text().to_owned(),
            theme.muted_foreground,
        )
        .into_any_element()
    } else {
        let mut list = v_flex()
            .id("external-secrets-set-attention")
            .w_full()
            .min_w_0()
            .gap_px()
            .child(heading(&ATTENTION_COLUMNS, theme));
        let mut open_group: Option<(&str, usize)> = None;
        let mut rows = model.attention.iter().peekable();
        while let Some(row) = rows.next() {
            let drawn = div()
                .when(row.row.child, |el| el.pl_4())
                .child(attention_row(row, theme));
            list = list.child(reveals.block(row.id.clone(), drawn, cx));
            if let Some(group) = row.row.group {
                let toggle = group_toggle(row, group);
                list = list.child(reveals.block(format!("{}/toggle", row.id), toggle, cx));
                open_group = (group.open && group.more > 0).then_some((&row.id, group.more));
            }
            if rows.peek().is_none_or(|next| !next.row.child)
                && let Some((id, more)) = open_group.take()
            {
                let key = format!("{id}/more");
                let drawn = more_rows(
                    key.clone(),
                    id.to_owned(),
                    more,
                    format!("And {more} more."),
                    theme,
                );
                list = list.child(reveals.block(key, drawn, cx));
            }
        }
        if model.attention_more > 0 {
            let key = "external-secrets-set-attention-more";
            let drawn = more_rows(
                key.to_owned(),
                ATTENTION_LIST.to_owned(),
                model.attention_more,
                left_out_text(model.attention_more, &model.attention_left_out),
                theme,
            );
            list = list.child(reveals.block(key, drawn, cx));
        }
        list.into_any_element()
    };
    section("Needs attention", theme)
        .children(model.notes.iter().enumerate().map(|(i, text)| {
            note(
                ("external-secrets-set-note", i),
                text.clone(),
                theme.muted_foreground,
            )
        }))
        .child(body)
}

/// Shows or hides what is behind the root cause `row`.
fn group_toggle(row: &SetAttention, group: Group) -> impl IntoElement + use<> {
    let label = group.toggle_label();
    h_flex().pl_4().child(
        Button::new(SharedString::from(format!("{}/toggle", row.id)))
            .label(label.clone())
            .accessibility_label(format!(
                "{label} behind {} {} on {}",
                row.row.kind.kind(),
                row.row.name,
                row.shown
            ))
            .ghost()
            .xsmall()
            .on_click(registry::on_click(ToggleExternalSecretsGroup {
                row: row.id.clone(),
            })),
    )
}

/// What of `list` is not drawn, and the control that draws more of it.
fn more_rows(
    id: String,
    list: String,
    more: usize,
    text: String,
    theme: &Theme,
) -> impl IntoElement + use<> {
    let next = more.min(MAX_ROWS);
    h_flex()
        .gap_2()
        .px_2()
        .child(note(
            SharedString::from(id.clone()),
            text,
            theme.muted_foreground,
        ))
        .child(
            Button::new(SharedString::from(format!("{id}/show")))
                .label(format!("Show {next} More"))
                .ghost()
                .xsmall()
                .on_click(registry::on_click(ShowMoreExternalSecrets { list })),
        )
}

fn attention_row(row: &SetAttention, theme: &Theme) -> impl IntoElement {
    let [_, kind, name, namespace, failure, message, synced] = ATTENTION_COLUMNS;
    let inner = &row.row;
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
                .child(cluster_cell(
                    &row.id,
                    &row.shown,
                    row.tag,
                    row.out_of_date,
                    theme,
                ))
                .child(cell(kind, inner.kind.kind(), theme))
                .child(cell(name, inner.name.clone(), theme))
                .child(cell(
                    namespace,
                    inner
                        .namespace
                        .clone()
                        .unwrap_or_else(|| NO_VALUE.to_owned()),
                    theme,
                ))
                .child(cell(failure, inner.failure.clone(), theme).text_color(theme.danger))
                .child(
                    cell(message, inner.message.clone(), theme).text_color(theme.muted_foreground),
                )
                .child(cell(synced, inner.last_synced.clone(), theme)),
        )
        .on_click(registry::on_click(inner.open.clone()))
}

const STORE_COLUMNS: [Column; 7] = [
    CLUSTER_COLUMN,
    column("Kind", Some(150.), 0.),
    column("Name", None, 40.),
    column("Namespace", Some(130.), 0.),
    column("Provider", Some(110.), 0.),
    column("Status", Some(115.), 80.),
    column("Read by", Some(100.), 60.),
];

fn stores_section(
    model: &SetModel,
    theme: &Theme,
    reveals: &mut Reveals<'_>,
    cx: &App,
) -> impl IntoElement + use<> {
    let body = if model.stores.is_empty() {
        note(
            "external-secrets-set-stores-empty",
            NO_STORES.to_owned(),
            theme.muted_foreground,
        )
        .into_any_element()
    } else {
        let mut list = v_flex()
            .id("external-secrets-set-stores")
            .w_full()
            .min_w_0()
            .gap_px()
            .child(heading(&STORE_COLUMNS, theme))
            .children(
                model
                    .stores
                    .iter()
                    .map(|row| reveals.block(row.id.clone(), store_row(row, theme), cx)),
            );
        if model.stores_more > 0 {
            let key = "external-secrets-set-stores-more";
            let drawn = more_rows(
                key.to_owned(),
                STORES_LIST.to_owned(),
                model.stores_more,
                left_out_text(model.stores_more, &model.stores_left_out),
                theme,
            );
            list = list.child(reveals.block(key, drawn, cx));
        }
        list.into_any_element()
    };
    section("Stores", theme).child(body)
}

fn store_row(row: &SetStore, theme: &Theme) -> impl IntoElement {
    let [_, kind, name, namespace, provider, status, readers] = STORE_COLUMNS;
    let inner = &row.row;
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
                .child(cluster_cell(
                    &row.id,
                    &row.shown,
                    row.tag,
                    row.out_of_date,
                    theme,
                ))
                .child(cell(kind, inner.kind.kind(), theme))
                .child(cell(name, inner.name.clone(), theme))
                .child(cell(
                    namespace,
                    inner
                        .namespace
                        .clone()
                        .unwrap_or_else(|| NO_VALUE.to_owned()),
                    theme,
                ))
                .child(cell(provider, inner.provider.clone(), theme))
                .child(
                    inner
                        .status_cell(status, theme)
                        .id(SharedString::from(format!("{}/status", row.id)))
                        .test_support(),
                )
                .child(
                    cell(readers, inner.readers_text(), theme)
                        .id(SharedString::from(format!("{}/read-by", row.id)))
                        .test_support(),
                ),
        )
        .on_click(registry::on_click(inner.open.clone()))
}

impl Render for ExternalSecretsSetView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let model = self.model_at(Timestamp::now(), cx);
        let theme = cx.theme();
        let reading_none = model.counted() == 0;
        let mut reveals = Reveals::new(&self.blocks, &self.scroll);
        let read = (!reading_none).then(|| {
            (
                tiles(
                    "external-secrets-set-count",
                    model.counts.iter().map(SetCount::tile).collect(),
                    theme,
                ),
                attention_section(&model, theme, &mut reveals, cx),
                stores_section(&model, theme, &mut reveals, cx),
            )
        });
        // Up and Down walk the rows, which are buttons.
        let screen = link_focus_then(
            v_flex().id("external-secrets-set"),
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
        .child(
            div()
                .text_lg()
                .child(format!("External Secrets · {}", self.label)),
        )
        .child(members_section(&model, theme))
        .when(reading_none, |el| {
            el.child(note(
                "external-secrets-set-status",
                NO_MEMBER_COUNTS.to_owned(),
                theme.muted_foreground,
            ))
        })
        .when_some(read, |el, (counts, attention, stores)| {
            el.child(counts).child(attention).child(stores)
        });
        div()
            .size_full()
            .min_w_0()
            .relative()
            .child(screen)
            // The pane's focus ring, for Tab.
            .when(self.focus.is_focused(window), |el| {
                el.child(
                    super::theme::pane_focus_ring(theme)
                        .id("external-secrets-set-focus-ring")
                        .test_support(),
                )
            })
    }
}

#[cfg(any(test, feature = "automation"))]
impl SetModel {
    /// The screen as the view tree shows it.
    pub(in crate::ui) fn view_state(&self) -> super::view_state::ExternalSecretsSetState {
        use super::view_state::{
            ExternalSecretsSetCountState, ExternalSecretsSetMemberState,
            ExternalSecretsSetRowState, ExternalSecretsSetState, ExternalSecretsSetStoreState,
        };
        ExternalSecretsSetState {
            members: self
                .members
                .iter()
                .map(|line| ExternalSecretsSetMemberState {
                    id: line.id.clone(),
                    cluster: line.cluster.clone(),
                    shown: line.shown.clone(),
                    state: line.state.name(),
                    failures: line.failures(),
                    detail: line.detail.clone(),
                })
                .collect(),
            counts: self
                .counts
                .iter()
                .map(|count| ExternalSecretsSetCountState {
                    kind: count.kind.plural(),
                    text: count.text.clone(),
                    failing: count.failing,
                    covered: count.covered,
                    of: count.of,
                })
                .collect(),
            attention: self
                .attention
                .iter()
                .map(|row| ExternalSecretsSetRowState {
                    id: row.id.clone(),
                    cluster: row.cluster.clone(),
                    out_of_date: row.out_of_date,
                    kind: row.row.kind.kind(),
                    name: row.row.name.clone(),
                    namespace: row.row.namespace.clone(),
                    failure: row.row.failure.clone(),
                    message: row.row.message.clone(),
                    hidden_behind: row.row.hidden_behind(),
                })
                .collect(),
            attention_more: self.attention_more,
            stores: self
                .stores
                .iter()
                .map(|row| ExternalSecretsSetStoreState {
                    id: row.id.clone(),
                    cluster: row.cluster.clone(),
                    out_of_date: row.out_of_date,
                    kind: row.row.kind.kind(),
                    name: row.row.name.clone(),
                    namespace: row.row.namespace.clone(),
                    provider: row.row.provider.clone(),
                    ready: row.row.ready.label(),
                    readers: row.row.readers,
                })
                .collect(),
            stores_more: self.stores_more,
            notes: self.notes.clone(),
        }
    }
}

#[cfg(any(test, feature = "automation"))]
impl ExternalSecretsSetView {
    pub(in crate::ui) fn view_state(&self, cx: &App) -> super::view_state::ExternalSecretsSetState {
        self.model_at(Timestamp::now(), cx).view_state()
    }
}

#[cfg(test)]
#[path = "external_secrets_set_tests.rs"]
mod tests;
