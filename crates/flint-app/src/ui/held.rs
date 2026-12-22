//! Says that something holds an object where it is, without opening its menu: a node protected
//! from Karpenter disruption, an autoscaler paused or held. A detail header shows it as a line
//! ([`note`]); a list row shows a short marker in its name cell ([`marker`]).
//!
//! The text is Flint's own, built from the object's state, never from server text.

use std::borrow::Cow;

use flint_core::autoscaler_hold::{self, HPA_HELD, HoldState, RowHold};
use flint_core::karpenter_protect::{self, Protection};
use flint_core::{KindId, Row};
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::Theme;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::*;
use serde_json::Value;

use super::list_model::{CHAR_WIDTH, MARKER_CHARS};
use super::resource_actions::hold_state_text;

/// What a protected node's detail header and marker tooltip say.
pub(super) const PROTECTED: &str =
    "Protected from Karpenter disruption (karpenter.sh/do-not-disrupt)";

/// What the marker on a held row reads.
const MARKER_TEXT: &str = "Hold";

/// The space between a name and its marker.
const MARKER_GAP: f32 = 4.;

/// The line a detail header shows for `object` of `kind`, if something holds it: Karpenter
/// protection on a node, or a pause or hold on an autoscaler.
pub(super) fn note(kind: &KindId, object: &Value) -> Option<String> {
    if kind.as_str() == "nodes" {
        return (karpenter_protect::state(object) == Protection::Protected)
            .then(|| PROTECTED.to_owned());
    }
    let state = autoscaler_hold::state(kind, object)?;
    state
        .is_held()
        .then(|| capitalized(&hold_state_text(state)))
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

/// What a row's marker says in its tooltip, if the row is held.
pub(super) fn row_tip(row: &Row) -> Option<Cow<'static, str>> {
    if row.protected_from_disruption() {
        return Some(PROTECTED.into());
    }
    Some(match row.hold()? {
        RowHold::Paused => capitalized(&hold_state_text(HoldState::Paused)).into(),
        RowHold::Held(count) => capitalized(&hold_state_text(HoldState::Held(count))).into(),
        // The list does not say whether its range was changed during the hold.
        RowHold::Saved(count) => format!("Held at {count} replicas ({HPA_HELD})").into(),
    })
}

/// The row's marker, with what holds it in its tooltip. `id` tells the row from any other of the
/// list.
pub(super) fn marker(id: &str, row: &Row, theme: &Theme) -> Option<AnyElement> {
    let tip = SharedString::from(row_tip(row)?);
    Some(tag(format!("held-{id}"), MARKER_TEXT, tip, theme))
}

/// A short word beside a row's name, [`MARKER_CHARS`] wide, that `tip` explains.
pub(super) fn tag(id: String, text: &'static str, tip: SharedString, theme: &Theme) -> AnyElement {
    div()
        .id(SharedString::from(id))
        .aria_label(tip.clone())
        .ml(px(MARKER_GAP))
        .w(crate::ui::text_size::at_base(
            MARKER_CHARS as f32 * CHAR_WIDTH - MARKER_GAP,
        ))
        .flex()
        .justify_center()
        .flex_none()
        .rounded_sm()
        .border_1()
        .border_color(theme.border)
        .text_xs()
        .text_color(theme.muted_foreground)
        .child(text)
        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
        .test_support()
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use flint_core::karpenter_protect;
    use flint_core::{KindId, Row};
    use serde_json::{Value, json};

    use super::{PROTECTED, note, row_tip};

    fn node(labels: Value, annotations: Value) -> Value {
        json!({"metadata": {"name": "n", "labels": labels, "annotations": annotations}})
    }

    #[test]
    fn a_protected_karpenter_node_says_so() {
        let protected = node(
            json!({"karpenter.sh/nodepool": "default"}),
            json!({"karpenter.sh/do-not-disrupt": "true"}),
        );
        assert_eq!(
            note(&KindId::new("", "nodes"), &protected).as_deref(),
            Some(PROTECTED)
        );
    }

    #[test]
    fn other_nodes_say_nothing() {
        let nodes = KindId::new("", "nodes");
        let unmanaged = node(json!({}), json!({"karpenter.sh/do-not-disrupt": "true"}));
        let unprotected = node(json!({"karpenter.sh/nodepool": "default"}), json!({}));
        let other = node(
            json!({"karpenter.sh/nodepool": "default"}),
            json!({"karpenter.sh/do-not-disrupt": "yes"}),
        );
        for object in [unmanaged, unprotected, other] {
            assert_eq!(note(&nodes, &object), None, "{object}");
        }
    }

    #[test]
    fn a_paused_or_held_scaled_object_says_so() {
        let scaled = KindId::new("keda.sh", "scaledobjects");
        let paused = json!({"metadata": {"annotations": {"autoscaling.keda.sh/paused": "true"}}});
        let held =
            json!({"metadata": {"annotations": {"autoscaling.keda.sh/paused-replicas": "3"}}});
        let scaling = json!({"metadata": {"annotations": {}}});
        assert_eq!(
            note(&scaled, &paused).as_deref(),
            Some("Paused at its current replicas")
        );
        assert_eq!(note(&scaled, &held).as_deref(), Some("Held at 3 replicas"));
        assert_eq!(note(&scaled, &scaling), None);
    }

    #[test]
    fn a_pod_is_never_held() {
        let pod = json!({"metadata": {"annotations": {"karpenter.sh/do-not-disrupt": "true"}}});
        assert_eq!(note(&KindId::pods(), &pod), None);
    }

    fn row(labels: &[(&str, &str)]) -> Row {
        Row {
            uid: "u".into(),
            name: "n".into(),
            namespace: None,
            resource_version: "1".into(),
            generation: None,
            created: None,
            labels: labels
                .iter()
                .map(|(k, v)| (Arc::from(*k), Arc::from(*v)))
                .collect(),
            controller_owner: None,
            cells: Box::new([]),
        }
    }

    #[test]
    fn a_row_is_held_only_when_its_protection_was_read() {
        let protected = row(&[(karpenter_protect::ROW_PROTECTED_KEY, "true")]);
        assert_eq!(row_tip(&protected).as_deref(), Some(PROTECTED));
        assert_eq!(row_tip(&row(&[("karpenter.sh/nodepool", "default")])), None);
    }
}
