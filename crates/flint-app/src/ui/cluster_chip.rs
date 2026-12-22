//! The chip that names the cluster a dock tab runs on, with the cluster's colour tag: on the tab,
//! in a shell's toolbar and in the port-forward form. A session outlives navigation, so its tab
//! may belong to another cluster than the one in the main area; a shell's toolbar says so.

// module-tests: workspace_dock_clusters.rs
use flint_core::settings::ClusterTag;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Theme, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::cluster_tag::{ClusterMark, tag_mark};
use super::tooltip_text::{SHOW_DELAY, cap_width};

/// The colour tag swatch inside a chip.
pub const CHIP_TAG: &str = "cluster-chip-tag";

/// How a tab's cluster relates to what the main area shows, when it is another one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Elsewhere {
    /// Another cluster is selected.
    Cluster,
    /// The object selected in the open set is on another cluster.
    Object,
    /// The open set does not hold it.
    Set,
}

impl Elsewhere {
    pub fn text(self) -> &'static str {
        match self {
            Elsewhere::Cluster => "Not the selected cluster",
            Elsewhere::Object => "Not the selected object's cluster",
            Elsewhere::Set => "Not in the open set",
        }
    }
}

/// What the workspace knows of a tab's cluster now.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TabMark {
    /// Its tag and access, as a question about the tab shows them.
    pub mark: Option<ClusterMark>,
    pub elsewhere: Option<Elsewhere>,
}

impl TabMark {
    pub fn tag(&self) -> Option<ClusterTag> {
        self.mark.as_ref()?.tag
    }
}

/// A tab's cluster, as its chip says it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClusterChip {
    /// Told apart from every other context's ([`super::dock_model::chip_labels`]).
    pub label: SharedString,
    /// The full context and its server.
    pub tooltip: SharedString,
    /// The context points elsewhere now, or left kubeconfig.
    pub stale: bool,
    pub mark: TabMark,
}

/// `chip` as a small outlined label, its tag's swatch before the name. Struck through in the
/// warning color once its context points elsewhere. `tooltip`: the chip has one of its own.
pub fn cluster_chip<I: Into<ElementId>>(
    id: I,
    chip: &ClusterChip,
    tooltip: bool,
    theme: &Theme,
) -> impl IntoElement + use<I> {
    let tip = chip.tooltip.clone();
    h_flex()
        .id(id)
        .when(tooltip, |el| {
            el.tooltip(move |window, cx| cap_width(Tooltip::new(tip.clone())).build(window, cx))
                .tooltip_show_delay(SHOW_DELAY)
        })
        .flex_none()
        .items_center()
        .gap_1()
        .px_1()
        .rounded_sm()
        .border_1()
        .border_color(theme.border)
        .whitespace_nowrap()
        .text_size(crate::ui::text_size::at_base(10.))
        .text_color(if chip.stale {
            theme.warning
        } else {
            theme.foreground
        })
        .when_some(chip.mark.tag(), |el, tag| {
            el.child(tag_mark(CHIP_TAG, tag, theme))
        })
        .child(
            div()
                .when(chip.stale, |el| el.line_through())
                .child(chip.label.clone()),
        )
        .test_support()
}
