//! The count tiles of the External Secrets screens: a kind's number, and below it, small, what
//! the number leaves out. A number that is not current or not complete never looks healthy.

// module-tests: external_secrets_tests.rs

use flint_core::external_secrets::EsKind;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Theme, h_flex, v_flex};
use gpui_kit::*;

use super::external_secrets_draw::Drawing;
use super::registry::{self, OpenExternalSecretsKind};

pub const TARGETS_UNCHECKED: &str = "Not all target Secrets checked";
pub const OUT_OF_DATE: &str = "Out of date";

/// How a tile looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Failing,
    /// Not read, not read in full, or read too long ago to be current.
    Unsure,
    Plain,
}

impl Tone {
    pub fn of(failing: usize, unsure: bool) -> Self {
        match (failing, unsure) {
            (1.., _) => Self::Failing,
            (0, true) => Self::Unsure,
            (0, false) => Self::Plain,
        }
    }
}

/// One kind's tile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tile {
    pub kind: EsKind,
    pub label: &'static str,
    /// Read out: everything the tile says.
    pub description: String,
    /// The number (`12, 2 failing`), or why there is none.
    pub value: String,
    pub tone: Tone,
    pub out_of_date: bool,
    /// Target Secrets were not all checked, so more may be failing than the number says.
    pub targets_unchecked: bool,
    /// What the number covers, when that is not everything.
    pub coverage: Option<String>,
}

/// The tiles, each a button with the element id (`prefix`, kind) that opens its kind's list.
pub fn tiles(
    prefix: &'static str,
    tiles: Vec<Tile>,
    on: &mut Drawing<'_, '_>,
) -> impl IntoElement + use<> {
    let theme = on.theme;
    h_flex()
        .id(SharedString::from(format!("{prefix}s")))
        .items_start()
        .flex_wrap()
        .gap_2()
        .w_full()
        .children(
            tiles
                .into_iter()
                .map(|tile| {
                    let key = format!("{prefix}-{}", tile.kind.plural());
                    on.block(key, draw(prefix, tile, theme))
                })
                .collect::<Vec<_>>(),
        )
}

fn draw(prefix: &'static str, tile: Tile, theme: &Theme) -> AnyElement {
    let (border, text) = match tile.tone {
        Tone::Failing => (theme.danger, theme.danger),
        Tone::Unsure => (theme.warning, theme.warning),
        Tone::Plain => (theme.border, theme.foreground),
    };
    let line = |part: &str, text: String, color: Hsla| {
        div()
            .id(SharedString::from(format!(
                "{prefix}-{}-{part}",
                tile.kind.plural()
            )))
            .aria_label(text.clone())
            .text_xs()
            .text_color(color)
            .child(text)
            .test_support()
    };
    let description = if tile.targets_unchecked {
        format!("{}. {TARGETS_UNCHECKED}", tile.description)
    } else {
        tile.description
    };
    let content = v_flex()
        .items_start()
        .min_w(px(126.))
        .max_w(px(296.))
        .gap_1()
        .whitespace_normal()
        .child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(tile.label),
        )
        .child(div().text_lg().text_color(text).child(tile.value))
        .children(
            tile.out_of_date
                .then(|| line("out-of-date", OUT_OF_DATE.to_owned(), theme.warning)),
        )
        .children(tile.targets_unchecked.then(|| {
            line(
                "targets-unchecked",
                TARGETS_UNCHECKED.to_owned(),
                theme.warning,
            )
        }))
        .children(
            tile.coverage
                .map(|coverage| line("coverage", coverage, theme.muted_foreground)),
        );
    Button::new((prefix, tile.kind as usize))
        .accessibility_label(description)
        .ghost()
        .h_auto()
        .p_3()
        .rounded(theme.radius)
        .border_1()
        .border_color(border)
        .child(content)
        .on_click(registry::on_click(OpenExternalSecretsKind {
            kind: tile.kind.kind().to_owned(),
        }))
        .into_any_element()
}
