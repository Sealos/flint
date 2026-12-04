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

use std::rc::Rc;

use flint_core::ClusterId;
use flint_core::external_secrets::{EsKind, EsoKinds};
use flint_core::handle::ReadPin;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, Sizable as _, Theme, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use jiff::Timestamp;

use super::external_secrets::{
    AGE_EVERY, AttentionRow, ExternalSecretsView, MAX_ROWS, NO_VALUE, Reads, ScreenModel, Status,
    StoreRow, kind_label,
};
use super::focus::{RevealBlocks, Reveals, link_focus_then};
use super::registry;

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
    pub access: Access,
}

/// What a member's line says it is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberState {
    /// Read: its rows are in the counts and lists.
    Counted,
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
        matches!(self, MemberState::Counted | MemberState::Empty)
    }

    fn label(self) -> &'static str {
        match self {
            MemberState::Counted => "Read",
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
    pub state: MemberState,
    /// What the line says besides its state (why, or how old the data is).
    pub detail: String,
}

impl MemberLine {
    pub fn description(&self) -> String {
        if self.detail.is_empty() {
            format!("{}: {}", self.shown, self.state.label())
        } else {
            format!("{}: {}. {}", self.shown, self.state.label(), self.detail)
        }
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
    /// The count as shown (`14, 3 failing on 2 of 3 clusters`, `Cannot be read`).
    pub text: String,
}

impl SetCount {
    pub fn description(&self) -> String {
        format!("{}: {}", self.label, self.text)
    }
}

/// One failing resource of a member.
#[derive(Debug, Clone, PartialEq)]
pub struct SetAttention {
    /// The element id: `external-secrets-set-attention-<index>-<kind>/<namespace>/<name>`.
    pub id: String,
    pub cluster: ClusterId,
    pub shown: String,
    /// The member's rows are from an earlier read.
    pub out_of_date: bool,
    pub row: AttentionRow,
}

impl SetAttention {
    pub fn description(&self) -> String {
        format!("{}: {}", self.shown, self.row.description())
    }
}

/// One store of a member.
#[derive(Debug, Clone, PartialEq)]
pub struct SetStore {
    /// The element id: `external-secrets-set-store-<index>-<kind>/<namespace>/<name>`.
    pub id: String,
    pub cluster: ClusterId,
    pub shown: String,
    pub out_of_date: bool,
    pub row: StoreRow,
}

impl SetStore {
    pub fn description(&self) -> String {
        format!("{}: {}", self.shown, self.row.description())
    }
}

/// What the model is built from, for one member.
#[derive(Debug, Clone)]
pub struct MemberFacts {
    pub cluster: ClusterId,
    pub shown: String,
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
    pub members: Vec<MemberLine>,
    pub counts: Vec<SetCount>,
    pub attention: Vec<SetAttention>,
    pub attention_more: usize,
    pub stores: Vec<SetStore>,
    pub stores_more: usize,
    pub notes: Vec<String>,
}

impl SetModel {
    /// How many members add what they were read.
    pub fn counted(&self) -> usize {
        self.members.iter().filter(|m| m.state.counts()).count()
    }

    pub fn build(facts: &[MemberFacts]) -> SetModel {
        let members: Vec<(MemberLine, Option<&ScreenModel>)> = facts
            .iter()
            .enumerate()
            .map(|(index, fact)| {
                let (state, detail) = classify(&fact.source);
                let line = MemberLine {
                    id: format!("external-secrets-set-member-{index}"),
                    cluster: fact.cluster.clone(),
                    shown: fact.shown.clone(),
                    state,
                    detail,
                };
                let model = match &fact.source {
                    Source::Screen { model, .. } if state.counts() => Some(model),
                    _ => None,
                };
                (line, model)
            })
            .collect();
        let of = members.len();
        let counts = EsKind::ALL
            .into_iter()
            .filter_map(|kind| count_of(kind, &members, of))
            .collect();
        let mut attention = Vec::new();
        let mut stores = Vec::new();
        let (mut attention_more, mut stores_more) = (0, 0);
        let mut notes = Vec::new();
        for (index, (line, model)) in members.iter().enumerate() {
            let Some(model) = model else { continue };
            let out_of_date = model.stale.is_some();
            attention_more += model.attention_more;
            stores_more += model.stores_more;
            attention.extend(model.attention.iter().map(|row| SetAttention {
                id: format!(
                    "external-secrets-set-attention-{index}-{}",
                    row_key(&row.id, "external-secrets-attention-")
                ),
                cluster: line.cluster.clone(),
                shown: line.shown.clone(),
                out_of_date,
                row: row.clone(),
            }));
            stores.extend(model.stores.iter().map(|row| SetStore {
                id: format!(
                    "external-secrets-set-store-{index}-{}",
                    row_key(&row.id, "external-secrets-store-")
                ),
                cluster: line.cluster.clone(),
                shown: line.shown.clone(),
                out_of_date,
                row: row.clone(),
            }));
            notes.extend(
                model
                    .notes
                    .iter()
                    .map(|note| format!("{}: {note}", line.shown)),
            );
        }
        attention_more += attention.len().saturating_sub(MAX_ROWS);
        attention.truncate(MAX_ROWS);
        stores_more += stores.len().saturating_sub(MAX_ROWS);
        stores.truncate(MAX_ROWS);
        SetModel {
            members: members.into_iter().map(|(line, _)| line).collect(),
            counts,
            attention,
            attention_more,
            stores,
            stores_more,
            notes,
        }
    }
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
            Status::Empty => (MemberState::Empty, EMPTY.to_owned()),
            Status::Ready => (
                MemberState::Counted,
                model.stale.clone().unwrap_or_default(),
            ),
        },
    }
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
    for (_, model) in members {
        let Some(model) = model else { continue };
        let Some(row) = model.counts.iter().find(|row| row.kind == kind) else {
            continue;
        };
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
    let mut text = if covered == 0 {
        "Cannot be read".to_owned()
    } else if failing == 0 {
        total.to_string()
    } else {
        format!("{total}, {failing} failing")
    };
    if out_of_date {
        text.push_str(" (out of date)");
    }
    if covered < of && covered > 0 {
        text.push_str(&format!(" on {covered} of {of} clusters"));
    }
    if unreadable > 0 && covered > 0 {
        text.push_str(&format!(
            "; {unreadable} cluster{} cannot be read",
            if unreadable == 1 { "" } else { "s" }
        ));
    }
    Some(SetCount {
        kind,
        label: kind_label(kind),
        failing,
        covered,
        of,
        text,
    })
}

/// One member: what the workspace said of it, and the screen reading it.
struct Member {
    cluster: ClusterId,
    shown: String,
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
                    access: MemberAccess::Closed(why),
                    _watch: None,
                },
                Access::Readable { pin, kinds, down } => {
                    self.reading((input.cluster, input.shown), (pin, kinds, down), before, cx)
                }
            };
            self.members.push(member);
        }
        cx.notify();
    }

    fn reading(
        &self,
        (cluster, shown): (ClusterId, String),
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

    pub fn model_at(&self, now: Timestamp, cx: &App) -> SetModel {
        let facts: Vec<MemberFacts> = self
            .members
            .iter()
            .map(|member| MemberFacts {
                cluster: member.cluster.clone(),
                shown: member.shown.clone(),
                source: match &member.access {
                    MemberAccess::Closed(why) => Source::Closed(why.clone()),
                    MemberAccess::Reading { view, down, .. } => Source::Screen {
                        model: view.read(cx).model_at(now),
                        down: down.clone(),
                    },
                },
            })
            .collect();
        SetModel::build(&facts)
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

/// A table column, as the single-cluster screen draws them.
#[derive(Clone, Copy)]
struct Column {
    label: &'static str,
    width: Option<f32>,
    min: f32,
}

const fn column(label: &'static str, width: Option<f32>, min: f32) -> Column {
    Column { label, width, min }
}

fn sized(el: Div, column: Column) -> Div {
    el.when_some(column.width, |el, width| el.w(px(width)))
        .when(column.width.is_none(), |el| el.flex_1())
        .min_w(px(column.min))
        .truncate()
}

fn cell(column: Column, text: impl Into<SharedString>, theme: &Theme) -> Div {
    sized(div(), column)
        .text_color(theme.foreground)
        .child(text.into())
}

fn heading(columns: &[Column], theme: &Theme) -> Div {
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

/// The Cluster cell: the member's name, and that its rows are out of date.
fn cluster_text(shown: &str, out_of_date: bool) -> String {
    if out_of_date {
        format!("{shown} (out of date)")
    } else {
        shown.to_owned()
    }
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
                        div()
                            .w(px(180.))
                            .flex_none()
                            .truncate()
                            .text_color(theme.foreground)
                            .child(line.shown.clone()),
                    )
                    .child(
                        div()
                            .w(px(110.))
                            .flex_none()
                            .text_color(if line.state.counts() {
                                theme.foreground
                            } else {
                                theme.warning
                            })
                            .child(line.state.label()),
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

fn counts_section(counts: &[SetCount], theme: &Theme) -> impl IntoElement + use<> {
    h_flex()
        .id("external-secrets-set-counts")
        .flex_wrap()
        .gap_2()
        .w_full()
        .children(counts.iter().map(|count| {
            v_flex()
                .id(("external-secrets-set-count", count.kind as usize))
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

const ATTENTION_COLUMNS: [Column; 7] = [
    column("Cluster", Some(150.), 60.),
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
            NOTHING_TO_ATTEND.to_owned(),
            theme.muted_foreground,
        )
        .into_any_element()
    } else {
        v_flex()
            .id("external-secrets-set-attention")
            .w_full()
            .min_w_0()
            .gap_px()
            .child(heading(&ATTENTION_COLUMNS, theme))
            .children(
                model
                    .attention
                    .iter()
                    .map(|row| reveals.block(row.id.clone(), attention_row(row, theme), cx)),
            )
            .when(model.attention_more > 0, |el| {
                el.child(note(
                    "external-secrets-set-attention-more",
                    format!("And {} more.", model.attention_more),
                    theme.muted_foreground,
                ))
            })
            .into_any_element()
    };
    section("Needs attention", theme).child(body)
}

fn attention_row(row: &SetAttention, theme: &Theme) -> impl IntoElement {
    let [cluster, kind, name, namespace, failure, message, synced] = ATTENTION_COLUMNS;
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
                .child(cell(
                    cluster,
                    cluster_text(&row.shown, row.out_of_date),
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
    column("Cluster", Some(150.), 60.),
    column("Kind", Some(150.), 0.),
    column("Name", None, 40.),
    column("Namespace", Some(130.), 0.),
    column("Provider", Some(110.), 0.),
    column("Status", Some(90.), 70.),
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
        v_flex()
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
            )
            .when(model.stores_more > 0, |el| {
                el.child(note(
                    "external-secrets-set-stores-more",
                    format!("And {} more.", model.stores_more),
                    theme.muted_foreground,
                ))
            })
            .into_any_element()
    };
    section("Stores", theme).child(body)
}

fn store_row(row: &SetStore, theme: &Theme) -> impl IntoElement {
    let [cluster, kind, name, namespace, provider, status, readers] = STORE_COLUMNS;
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
                .child(cell(
                    cluster,
                    cluster_text(&row.shown, row.out_of_date),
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
                    cell(status, inner.ready, theme)
                        .id(SharedString::from(format!("{}/status", row.id)))
                        .when(inner.ready == "Not ready", |el| el.text_color(theme.danger))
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
                counts_section(&model.counts, theme),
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
            el.child(counts).child(attention).child(stores).children(
                model.notes.iter().enumerate().map(|(i, text)| {
                    note(
                        ("external-secrets-set-note", i),
                        text.clone(),
                        theme.muted_foreground,
                    )
                }),
            )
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
                    ready: row.row.ready,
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
