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
use super::text_size::at_base;
use super::tooltip_text::{SHOW_DELAY, cap_width};

/// What a screen's lists are drawn with.
pub struct Drawing<'a, 'b> {
    /// What the screen's element ids start with.
    pub prefix: &'static str,
    /// The screen is a set's: rows say which cluster they are on.
    pub set: bool,
    /// How wide the screen is, at the default text size. Unknown before its first layout, which
    /// counts as wide.
    pub width: Option<f32>,
    pub theme: &'a Theme,
    /// Why the refreshes are off, when they are.
    pub read_only: Option<&'a str>,
    /// The blocks that Up and Down scroll to.
    pub reveals: &'a mut Reveals<'b>,
    pub cx: &'a App,
}

impl Drawing<'_, '_> {
    pub fn block(
        &mut self,
        key: impl Into<SharedString>,
        child: impl IntoElement,
    ) -> Stateful<Div> {
        self.reveals.block(key, child, self.cx)
    }

    /// What a row whose columns need `columns` takes, with the cluster of a set's row.
    fn whole(&self, columns: f32) -> f32 {
        columns
            + if self.set {
                CLUSTER_COLUMN.min + GAP
            } else {
                0.
            }
    }

    /// Whether a list whose columns need `columns` drops the lesser ones: a name that can be read
    /// says more than every column cut to "…".
    fn narrow(&self, columns: f32) -> bool {
        (self.width).is_some_and(|width| width - SCREEN_PADDING < self.whole(columns))
    }

    /// A list with its heading: `columns`, then the heading of what is beside its rows.
    fn list(
        &self,
        name: &str,
        columns: &[Column],
        after: Option<AnyElement>,
        room: Room,
    ) -> Stateful<Div> {
        let cluster = self.set.then_some(CLUSTER_COLUMN);
        let columns: Vec<Column> = cluster.into_iter().chain(columns.iter().copied()).collect();
        v_flex()
            .id(SharedString::from(format!("{}-{name}", self.prefix)))
            .w_full()
            .min_w_0()
            .gap_px()
            .child(with_refresh(
                with_read_by(heading(&columns, self.theme), after),
                None,
                room,
            ))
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
/// window; one without starts at [`NAME_WIDTH`] and takes what is left as well. Each keeps a readable
/// minimum. Where they don't fit even so, only the ones that say most are shown (name, status, read
/// by), and the row's tooltip has the rest.
#[derive(Clone, Copy)]
struct Column {
    label: &'static str,
    width: Option<f32>,
    min: f32,
}

const fn column(label: &'static str, width: Option<f32>, min: f32) -> Column {
    Column { label, width, min }
}

/// What a name wants: most show in full.
const NAME_WIDTH: f32 = 240.;
/// Between the cells of a row (`gap_3`).
const GAP: f32 = 12.;
/// Left and right of what the screen shows (`p_4`).
const SCREEN_PADDING: f32 = 32.;
/// The stores' columns and Read by at their narrowest, with the gaps between them and the row's
/// padding.
const WIDE_STORES: f32 = 538.;
/// The same for what needs attention.
const WIDE_ATTENTION: f32 = 474.;

fn sized(el: Div, column: Column) -> Div {
    el.when_some(column.width, |el, width| el.w(at_base(width)))
        .when(column.width.is_none(), |el| {
            el.flex_grow(1.)
                .flex_shrink(1.)
                .flex_basis(at_base(NAME_WIDTH))
        })
        .min_w(at_base(column.min))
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

/// The room beside a table's rows for their Refresh buttons.
#[derive(Clone, Copy)]
struct Room {
    /// The buttons' width; zero where no row has one.
    button: f32,
    /// What a row needs to be read. With less beside its button, the button goes below it.
    row: f32,
}

/// `row` with its Refresh button, or the room for one, after it.
fn with_refresh(row: impl IntoElement, refresh: Option<AnyElement>, room: Room) -> Div {
    h_flex()
        .flex_wrap()
        .w_full()
        .min_w_0()
        .gap_x_2()
        .child(
            div()
                .flex_grow(1.)
                .flex_shrink(1.)
                .flex_basis(at_base(room.row))
                .min_w_0()
                .child(row),
        )
        .when(room.button > 0., |el| {
            el.child(div().flex_none().w(at_base(room.button)).children(refresh))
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
    column("Kind", Some(150.), 84.),
    column("Name", None, 90.),
    column("Namespace", Some(130.), 68.),
    column("Type", Some(140.), 90.),
    column("Last synced", Some(90.), 78.),
];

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
    let refreshes = items.iter().any(|item| item.row.refresh.is_some());
    let narrow = on.narrow(WIDE_ATTENTION);
    let room = Room {
        button: if refreshes { 96. } else { 0. },
        row: if narrow {
            220.
        } else {
            on.whole(WIDE_ATTENTION)
        },
    };
    let mut list = match narrow {
        true => {
            let [_, name, _, failure, _] = ATTENTION_COLUMNS;
            on.list("attention", &[name, failure], None, room)
        }
        false => on.list("attention", &ATTENTION_COLUMNS, None, room),
    };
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
        let drawn = with_refresh(attention_row(item, narrow, on.theme), refresh, room)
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

/// The name in a list that has no Namespace column.
pub(super) fn placed_name(namespace: Option<&str>, name: &str) -> String {
    match namespace {
        Some(namespace) => format!("{namespace}/{name}"),
        None => name.to_owned(),
    }
}

fn attention_row(
    item: &Item<'_, AttentionRow>,
    narrow: bool,
    theme: &Theme,
) -> impl IntoElement + use<> {
    let [kind, name, namespace, failure, synced] = ATTENTION_COLUMNS;
    let row = item.row;
    let shown_name = match narrow {
        true => placed_name(row.namespace.as_deref(), &row.name),
        false => row.name.clone(),
    };
    let cells = h_flex()
        .w_full()
        .min_w_0()
        .gap_3()
        .text_xs()
        .children(
            item.member
                .map(|member| cluster_cell(item.id, member, theme)),
        )
        .when(!narrow, |el| el.child(cell(kind, row.kind.kind(), theme)))
        .child(
            cell(name, shown_name, theme)
                .id(SharedString::from(format!("{}/name", item.id)))
                .test_support(),
        )
        .when(!narrow, |el| {
            let shown = row.namespace.clone().unwrap_or_else(|| NO_VALUE.to_owned());
            el.child(cell(namespace, shown, theme))
        })
        .child(cell(failure, row.failure.clone(), theme).text_color(theme.danger))
        .when(!narrow, |el| {
            el.child(cell(synced, row.last_synced.clone(), theme))
        });
    let message = div().text_xs().text_color(theme.muted_foreground).child(
        div()
            .id(SharedString::from(format!("{}/message", item.id)))
            .aria_label(row.message.clone())
            .whitespace_normal()
            .line_clamp(4)
            .child(row.message.clone())
            .test_support(),
    );
    let full = if row.last_synced == NO_VALUE {
        item.description.clone()
    } else {
        format!("{} Last synced {} ago.", item.description, row.last_synced)
    };
    // The reason has lines of its own at any width: beside the cells it would be cut first, and it
    // is what a person opens the row for.
    let shown = v_flex().w_full().min_w_0().child(cells).child(message);
    Button::new(SharedString::from(item.id.to_owned()))
        .accessibility_label(format!("Open {}", item.description))
        .ghost()
        .small()
        .h_auto()
        .py_0p5()
        .w_full()
        .child(with_full_text(shown, item.id, full))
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

/// The width of the Read by buttons beside the rows of the stores table: the column's narrowest
/// width and the gap before it.
const READ_BY_WIDTH: f32 = 60. + GAP;

const STORE_COLUMNS: [Column; 5] = [
    column("Kind", Some(150.), 84.),
    column("Name", None, 90.),
    column("Namespace", Some(130.), 68.),
    column("Provider", Some(110.), 60.),
    column("Status", Some(115.), 96.),
];

/// The stores table.
pub fn stores_table(
    items: &[Item<'_, StoreRow>],
    left: Option<Left>,
    on: &mut Drawing<'_, '_>,
) -> AnyElement {
    let narrow = on.narrow(WIDE_STORES);
    let takes = || items.iter().filter_map(|item| item.row.refresh.as_ref());
    let room = Room {
        // Wider while a button says that it takes only part.
        button: if takes().any(|(takes, _)| takes.is_part()) {
            196.
        } else if takes().next().is_some() {
            96.
        } else {
            0.
        },
        row: if narrow { 300. } else { on.whole(WIDE_STORES) },
    };
    // The Cluster column of a narrow set takes the room of Read by, which then goes below its row.
    let read_by_below = narrow && on.set;
    let read_by = (!read_by_below).then(|| {
        div()
            .px_1()
            .text_xs()
            .text_color(on.theme.muted_foreground)
            .child("Read by")
            .into_any_element()
    });
    let mut list = match narrow {
        true => {
            let [_, name, _, _, status] = STORE_COLUMNS;
            on.list("stores", &[name, status], read_by, room)
        }
        false => on.list("stores", &STORE_COLUMNS, read_by, room),
    };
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
        let read_by = read_by_button(item, read_by_below).into_any_element();
        let (beside, below) = match read_by_below {
            true => (None, Some(h_flex().pl_4().child(read_by))),
            false => (Some(read_by), None),
        };
        let drawn = with_read_by(store_row(item, narrow, on.theme), beside);
        let drawn = v_flex()
            .w_full()
            .min_w_0()
            .child(with_refresh(drawn, refresh, room))
            .children(below);
        list = list.child(on.block(item.id.to_owned(), drawn));
    }
    list.children(more_of_list("stores", STORES_LIST, left, on))
        .into_any_element()
}

fn store_row(item: &Item<'_, StoreRow>, narrow: bool, theme: &Theme) -> impl IntoElement + use<> {
    let [kind, name, namespace, provider, status] = STORE_COLUMNS;
    let row = item.row;
    let shown_name = match narrow {
        true => placed_name(row.namespace.as_deref(), &row.name),
        false => row.name.clone(),
    };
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
                .when(!narrow, |el| el.child(cell(kind, row.kind.kind(), theme)))
                .child(
                    cell(name, shown_name, theme)
                        .id(SharedString::from(format!("{}/name", item.id)))
                        .test_support(),
                )
                .when(!narrow, |el| {
                    let shown = row.namespace.clone().unwrap_or_else(|| NO_VALUE.to_owned());
                    el.child(cell(namespace, shown, theme)).child(cell(
                        provider,
                        row.provider.clone(),
                        theme,
                    ))
                })
                .child(
                    cell(status, row.status_text(), theme)
                        .when(row.ready == StoreStatus::NotReady, |el| {
                            el.text_color(theme.danger)
                        })
                        .id(SharedString::from(format!("{}/status", item.id)))
                        .test_support(),
                ),
            item.id,
            item.description.clone(),
        ))
        .on_click(registry::on_click(row.open.clone()))
}

/// `row`, or the stores' heading, with its Read by beside it, when that is where it goes.
fn with_read_by(row: impl IntoElement, read_by: Option<AnyElement>) -> Div {
    h_flex()
        .w_full()
        .min_w_0()
        .child(div().flex_1().min_w_0().child(row))
        .children(read_by.map(|el| div().flex_none().w(at_base(READ_BY_WIDTH)).child(el)))
}

/// How many `ExternalSecret`s read from the store `item`, as a button that opens their list. Off
/// where they could not be listed. `named` where no heading says what the number is.
fn read_by_button(item: &Item<'_, StoreRow>, named: bool) -> impl IntoElement + use<> {
    let row = item.row;
    let on = item
        .member
        .map_or_else(String::new, |member| format!(" on {}", member.shown));
    Button::new(SharedString::from(format!("{}/read-by", item.id)))
        .label(match named {
            true => format!("Read by {}", row.readers_text()),
            false => row.readers_text(),
        })
        .accessibility_label(format!(
            "Read by {}: open the ExternalSecrets that read from {} {}{on}",
            row.readers_text(),
            row.kind.kind(),
            row.name
        ))
        .ghost()
        .xsmall()
        .disabled(row.open_readers.is_none())
        .when_some(row.open_readers.clone(), |el, open| {
            el.on_click(registry::on_click(open))
        })
}
