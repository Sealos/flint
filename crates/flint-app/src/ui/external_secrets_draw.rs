//! How both External Secrets screens draw their rows: the needs-attention list and the stores
//! table, of one cluster or, with a Cluster column, of a set.

// module-tests: external_secrets_tests.rs

use flint_core::settings::ClusterTag;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Disableable as _, Sizable as _, Theme, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::cluster_tag::tag_mark;
use super::external_secrets::{AttentionRow, NO_VALUE, StoreRow, StoreStatus};
use super::external_secrets_rows::{ATTENTION_LIST, MAX_ROWS, STORES_LIST};
use super::external_secrets_tiles::OUT_OF_DATE;
use super::focus::Reveals;
use super::registry::{self, ShowMoreExternalSecrets, ToggleExternalSecretsGroup};
use super::tooltip_text::{SHOW_DELAY, cap_width};

/// What a screen's lists are drawn with.
pub struct Drawing<'a, 'b> {
    /// What the screen's element ids start with.
    pub prefix: &'static str,
    /// The screen is a set's: rows say which cluster they are on.
    pub set: bool,
    pub theme: &'a Theme,
    /// Why the refreshes are off, when they are.
    pub read_only: Option<&'a str>,
    /// The blocks that Up and Down scroll to.
    pub reveals: &'a mut Reveals<'b>,
    pub cx: &'a App,
}

impl Drawing<'_, '_> {
    fn block(&mut self, key: impl Into<SharedString>, child: impl IntoElement) -> Stateful<Div> {
        self.reveals.block(key, child, self.cx)
    }

    /// The columns' names.
    fn heading(&self, columns: &[Column]) -> Div {
        let cluster = self.set.then_some(CLUSTER_COLUMN);
        let columns: Vec<Column> = cluster.into_iter().chain(columns.iter().copied()).collect();
        heading(&columns, self.theme)
    }

    fn list(&self, name: &str, heading: Div, width: f32) -> Stateful<Div> {
        v_flex()
            .id(SharedString::from(format!("{}-{name}", self.prefix)))
            .w_full()
            .min_w_0()
            .gap_px()
            .child(with_refresh(heading, None, width))
    }
}

/// One row as its screen draws it.
pub struct Item<'a, R> {
    /// The element id.
    pub id: &'a str,
    pub row: &'a R,
    /// Read out, after "Open".
    pub description: String,
    /// The cluster it is on, in a set.
    pub member: Option<Member<'a>>,
}

/// The cluster a set's row is on.
#[derive(Clone, Copy)]
pub struct Member<'a> {
    pub shown: &'a str,
    pub tag: Option<ClusterTag>,
    pub out_of_date: bool,
}

/// The rows of a list that are not drawn: how many, and the text that says so.
pub struct Left {
    pub more: usize,
    pub text: String,
}

pub fn section(title: &'static str, theme: &Theme) -> Div {
    v_flex().gap_2().w_full().min_w_0().child(
        div()
            .text_sm()
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme.muted_foreground)
            .child(title),
    )
}

pub fn note(id: impl Into<ElementId>, text: String, color: Hsla) -> AnyElement {
    div()
        .id(id)
        .aria_label(text.clone())
        .text_sm()
        .text_color(color)
        .child(text)
        .test_support()
        .into_any_element()
}

/// A table column. One with a `width` starts at it and shrinks, down to `min`, in a narrow
/// window; one without takes what is left, down to `min` too. The columns that say most (name,
/// status, read by) keep a readable minimum; the others give way first.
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
        .text_xs()
        .text_color(theme.muted_foreground)
        .children(
            columns
                .iter()
                .map(|column| sized(div(), *column).child(column.label)),
        )
}

/// Wide enough, at its narrowest, for a colour tag and "Out of date".
const CLUSTER_COLUMN: Column = column("Cluster", Some(170.), 90.);

/// The Cluster cell of the row `id`: the member's colour tag and name, and that its rows are out
/// of date, which a long name does not push out.
fn cluster_cell(id: &str, member: Member<'_>, theme: &Theme) -> impl IntoElement + use<> {
    sized(h_flex(), CLUSTER_COLUMN)
        .gap_1()
        .children(member_name(id, member.shown, member.tag, theme))
        .when(member.out_of_date, |el| {
            el.child(
                div()
                    .id(SharedString::from(format!("{id}/out-of-date")))
                    .aria_label(OUT_OF_DATE)
                    .flex_none()
                    .text_color(theme.warning)
                    .child(OUT_OF_DATE)
                    .test_support(),
            )
        })
        .id(SharedString::from(format!("{id}/cluster")))
        .test_support()
}

/// A cluster's colour tag, if it has one, and its name, cut where there is no room.
pub fn member_name(
    id: &str,
    shown: &str,
    tag: Option<ClusterTag>,
    theme: &Theme,
) -> impl Iterator<Item = AnyElement> + use<> {
    let tag = tag.map(|tag| {
        tag_mark(SharedString::from(format!("{id}/tag")), tag, theme).into_any_element()
    });
    let name = div()
        .min_w_0()
        .truncate()
        .text_color(theme.foreground)
        .child(shown.to_owned());
    tag.into_iter().chain([name.into_any_element()])
}

/// The width of the column of Refresh buttons, at the end of each table.
const REFRESH_WIDTH: f32 = 96.;
/// As [`REFRESH_WIDTH`], for the stores table while a button says it takes only part.
const REFRESH_PART_WIDTH: f32 = 170.;

/// `row` with its Refresh button, or the room for one, `width` wide after it. No room is left
/// where `width` is zero.
fn with_refresh(row: impl IntoElement, refresh: Option<AnyElement>, width: f32) -> Div {
    h_flex()
        .w_full()
        .min_w_0()
        .gap_2()
        .child(div().flex_1().min_w_0().child(row))
        .when(width > 0., |el| {
            el.child(div().flex_none().w(px(width)).children(refresh))
        })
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

const ATTENTION_COLUMNS: [Column; 5] = [
    column("Kind", Some(150.), 0.),
    column("Name", None, 40.),
    column("Namespace", Some(130.), 0.),
    column("Type", Some(140.), 70.),
    column("Last synced", Some(80.), 60.),
];

/// The room the message wants beside the other cells. With less it has a line of its own below
/// them, so the reason can be read in a narrow window without opening the row.
const MESSAGE_WIDTH: f32 = 260.;

/// `cells` with `message` beside them, or below where there is no room for both.
fn with_message(cells: Div, message: Div, set: bool) -> Div {
    let width = if set { 700. } else { 540. };
    h_flex()
        .flex_wrap()
        .w_full()
        .min_w_0()
        .gap_x_3()
        .child(
            cells
                .flex_grow(1.)
                .flex_shrink(1.)
                .flex_basis(px(width))
                .min_w_0(),
        )
        .child(
            message
                .flex_grow(1.)
                .flex_shrink(1.)
                .flex_basis(px(MESSAGE_WIDTH))
                .min_w_0()
                .truncate(),
        )
}

/// `row`, whose cells may be cut, with all of `text` on hover.
fn with_full_text(row: Div, id: &str, text: String) -> Stateful<Div> {
    row.id(SharedString::from(format!("{id}/cells")))
        .tooltip(move |window, cx| cap_width(Tooltip::new(text.clone())).build(window, cx))
        .tooltip_show_delay(SHOW_DELAY)
}

/// The needs-attention list: each root cause, what is behind it while its group is open, and the
/// controls that show more.
pub fn attention_list(
    items: &[Item<'_, AttentionRow>],
    left: Option<Left>,
    on: &mut Drawing<'_, '_>,
) -> AnyElement {
    let width = if items.iter().any(|item| item.row.refresh.is_some()) {
        REFRESH_WIDTH
    } else {
        0.
    };
    let message = div()
        .text_xs()
        .text_color(on.theme.muted_foreground)
        .child("Message");
    let heading = with_message(on.heading(&ATTENTION_COLUMNS), message, on.set).px_2();
    let mut list = on.list("attention", heading, width);
    // The group whose "show more" comes after its last child.
    let mut open_group: Option<(&str, usize)> = None;
    let mut rows = items.iter().peekable();
    while let Some(item) = rows.next() {
        let row = item.row;
        let refresh = row.refresh.clone().map(|action| {
            refresh_button(
                format!("{}/refresh", item.id),
                "Refresh…".to_owned(),
                format!(
                    "Refresh ExternalSecret {} in {}…",
                    row.name,
                    row.namespace.as_deref().unwrap_or_default()
                ),
                action,
                on.read_only.or(row.refresh_off.as_deref()),
            )
        });
        let drawn = with_refresh(attention_row(item, on.theme), refresh, width)
            .when(row.child, |el| el.pl_4());
        list = list.child(on.block(item.id.to_owned(), drawn));
        if let Some(group) = row.group {
            let toggle = group_toggle(item, group.toggle_label());
            list = list.child(on.block(format!("{}/toggle", item.id), toggle));
            open_group = (group.open && group.more > 0).then_some((item.id, group.more));
        }
        if rows.peek().is_none_or(|next| !next.row.child)
            && let Some((id, more)) = open_group.take()
        {
            let text = format!("And {more} more.");
            let drawn = more_rows(format!("{id}/more"), id, Left { more, text }, on.theme);
            list = list.child(on.block(format!("{id}/more"), drawn));
        }
    }
    list.children(more_of_list("attention", ATTENTION_LIST, left, on))
        .into_any_element()
}

fn attention_row(item: &Item<'_, AttentionRow>, theme: &Theme) -> impl IntoElement + use<> {
    let [kind, name, namespace, failure, synced] = ATTENTION_COLUMNS;
    let row = item.row;
    let cells = h_flex()
        .gap_3()
        .text_xs()
        .children(
            item.member
                .map(|member| cluster_cell(item.id, member, theme)),
        )
        .child(cell(kind, row.kind.kind(), theme))
        .child(cell(name, row.name.clone(), theme))
        .child(cell(
            namespace,
            row.namespace.clone().unwrap_or_else(|| NO_VALUE.to_owned()),
            theme,
        ))
        .child(cell(failure, row.failure.clone(), theme).text_color(theme.danger))
        .child(cell(synced, row.last_synced.clone(), theme));
    let message = div().text_xs().text_color(theme.muted_foreground).child(
        div()
            .id(SharedString::from(format!("{}/message", item.id)))
            .aria_label(row.message.clone())
            .truncate()
            .child(row.message.clone())
            .test_support(),
    );
    let shown = with_message(cells, message, item.member.is_some());
    Button::new(SharedString::from(item.id.to_owned()))
        .accessibility_label(format!("Open {}", item.description))
        .ghost()
        .small()
        .h_auto()
        .py_0p5()
        .w_full()
        .child(with_full_text(shown, item.id, item.description.clone()))
        .on_click(registry::on_click(row.open.clone()))
}

/// Shows or hides what is behind the root cause `item`.
fn group_toggle(item: &Item<'_, AttentionRow>, label: String) -> impl IntoElement + use<> {
    let on = item
        .member
        .map_or_else(String::new, |member| format!(" on {}", member.shown));
    h_flex().pl_4().child(
        Button::new(SharedString::from(format!("{}/toggle", item.id)))
            .label(label.clone())
            .accessibility_label(format!(
                "{label} behind {} {}{on}",
                item.row.kind.kind(),
                item.row.name
            ))
            .ghost()
            .xsmall()
            .on_click(registry::on_click(ToggleExternalSecretsGroup {
                row: item.id.to_owned(),
            })),
    )
}

/// The control after the list `name` that draws more of it, when some of it is `left`.
fn more_of_list(
    name: &str,
    list: &str,
    left: Option<Left>,
    on: &mut Drawing<'_, '_>,
) -> Option<Stateful<Div>> {
    let key = format!("{}-{name}-more", on.prefix);
    let drawn = more_rows(key.clone(), list, left?, on.theme);
    Some(on.block(key, drawn))
}

/// What of `list` is not drawn, and the control that draws more of it.
fn more_rows(id: String, list: &str, left: Left, theme: &Theme) -> impl IntoElement + use<> {
    let next = left.more.min(MAX_ROWS);
    let list = list.to_owned();
    h_flex()
        .gap_2()
        .px_2()
        .child(note(
            SharedString::from(id.clone()),
            left.text,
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

const STORE_COLUMNS: [Column; 6] = [
    column("Kind", Some(150.), 0.),
    column("Name", None, 40.),
    column("Namespace", Some(130.), 0.),
    column("Provider", Some(110.), 0.),
    column("Status", Some(115.), 80.),
    column("Read by", Some(100.), 60.),
];

/// The stores table.
pub fn stores_table(
    items: &[Item<'_, StoreRow>],
    left: Option<Left>,
    on: &mut Drawing<'_, '_>,
) -> AnyElement {
    let takes = || items.iter().filter_map(|item| item.row.refresh.as_ref());
    let width = if takes().any(|(takes, _)| takes.is_part()) {
        REFRESH_PART_WIDTH
    } else if takes().next().is_some() {
        REFRESH_WIDTH
    } else {
        0.
    };
    let mut list = on.list("stores", on.heading(&STORE_COLUMNS).px_2(), width);
    for item in items {
        let row = item.row;
        let refresh = row.refresh.clone().map(|(takes, action)| {
            refresh_button(
                format!("{}/refresh", item.id),
                takes.label(),
                format!(
                    "{} behind {} {}…",
                    takes.description(),
                    row.kind.kind(),
                    row.name
                ),
                action,
                on.read_only.or(row.refresh_off.as_deref()),
            )
        });
        let drawn = with_refresh(store_row(item, on.theme), refresh, width);
        list = list.child(on.block(item.id.to_owned(), drawn));
    }
    list.children(more_of_list("stores", STORES_LIST, left, on))
        .into_any_element()
}

fn store_row(item: &Item<'_, StoreRow>, theme: &Theme) -> impl IntoElement + use<> {
    let [kind, name, namespace, provider, status, readers] = STORE_COLUMNS;
    let row = item.row;
    Button::new(SharedString::from(item.id.to_owned()))
        .accessibility_label(format!("Open {}", item.description))
        .ghost()
        .small()
        .w_full()
        .child(with_full_text(
            h_flex()
                .w_full()
                .min_w_0()
                .gap_3()
                .text_xs()
                .children(
                    item.member
                        .map(|member| cluster_cell(item.id, member, theme)),
                )
                .child(cell(kind, row.kind.kind(), theme))
                .child(cell(name, row.name.clone(), theme))
                .child(cell(
                    namespace,
                    row.namespace.clone().unwrap_or_else(|| NO_VALUE.to_owned()),
                    theme,
                ))
                .child(cell(provider, row.provider.clone(), theme))
                .child(
                    cell(status, row.status_text(), theme)
                        .when(row.ready == StoreStatus::NotReady, |el| {
                            el.text_color(theme.danger)
                        })
                        .id(SharedString::from(format!("{}/status", item.id)))
                        .test_support(),
                )
                .child(
                    cell(readers, row.readers_text(), theme)
                        .id(SharedString::from(format!("{}/read-by", item.id)))
                        .test_support(),
                ),
            item.id,
            item.description.clone(),
        ))
        .on_click(registry::on_click(row.open.clone()))
}
