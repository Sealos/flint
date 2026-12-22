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

use super::list_model::{CHAR_WIDTH, word_chars};
use super::resource_actions::{hold_now_text, hold_state_text};

/// What a protected node's detail header and marker tooltip say.
pub(super) const PROTECTED: &str =
    "Protected from Karpenter disruption (karpenter.sh/do-not-disrupt)";

/// What a node says whose `do-not-disrupt` holds another value than `"true"`.
const NOT_PROTECTED: &str = "Not protected from Karpenter disruption: its \
                             karpenter.sh/do-not-disrupt is not \"true\", which Karpenter does not \
                             read as protection";

/// What a node Karpenter has already chosen to disrupt says, protected or not.
const DISRUPTING: &str =
    "Karpenter has already chosen this node for disruption (karpenter.sh/disrupted)";

/// The space between a name and its marker.
const MARKER_GAP: f32 = 4.;

/// A line of a detail header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Note {
    pub text: String,
    /// What it says may not hold: it is drawn as a warning.
    pub uncertain: bool,
}

impl Note {
    pub(super) fn color(&self, theme: &Theme) -> Hsla {
        if self.uncertain {
            theme.warning
        } else {
            theme.muted_foreground
        }
    }
}

/// The line a detail header shows for `object` of `kind`, if something holds it, or says so
/// without it being certain: Karpenter protection on a node, or a pause or hold on an autoscaler.
pub(super) fn note(kind: &KindId, object: &Value) -> Option<Note> {
    let (text, uncertain) = if kind.as_str() == "nodes" {
        node_note(object)?
    } else {
        let state = autoscaler_hold::state(kind, object)?;
        let workload = autoscaler_hold::workload(kind, object);
        let uncertain = match state {
            HoldState::Unreadable | HoldState::UnreadableRange => true,
            HoldState::Scaling => workload.reports_paused,
            _ => false,
        };
        if !uncertain && !state.is_held() {
            return None;
        }
        (capitalized(&hold_now_text(state, &workload)), uncertain)
    };
    Some(Note { text, uncertain })
}

/// [`note`] of the node `object`: nothing of one Karpenter does not manage.
fn node_note(object: &Value) -> Option<(String, bool)> {
    let protection = karpenter_protect::state(object);
    if protection == Protection::NotManaged {
        return None;
    }
    let says = match protection {
        Protection::Protected => Some(PROTECTED),
        Protection::Other => Some(NOT_PROTECTED),
        _ => None,
    };
    if !karpenter_protect::is_disrupting(object) {
        return says.map(|text| (text.to_owned(), protection == Protection::Other));
    }
    let text = match says {
        Some(text) => format!("{DISRUPTING}. {text}"),
        None => DISRUPTING.to_owned(),
    };
    Some((text, true))
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

/// What a held row's marker reads: a protected node's says what its header does, and "Held" is
/// only said of an autoscaler.
pub(super) fn marker_text(row: &Row) -> Option<&'static str> {
    if row.protected_from_disruption() {
        return Some("Protected");
    }
    Some(match row.hold()? {
        RowHold::Paused => "Paused",
        RowHold::Held(_) => "Held",
        // The list gives no range, so the hold may have been overridden since.
        RowHold::Saved(_) => "Hold saved",
    })
}

/// What a row's marker says in its tooltip and to assistive technology, if the row is held.
pub(super) fn row_tip(row: &Row) -> Option<Cow<'static, str>> {
    if row.protected_from_disruption() {
        return Some(PROTECTED.into());
    }
    Some(match row.hold()? {
        RowHold::Paused => capitalized(&hold_state_text(HoldState::Paused)).into(),
        RowHold::Held(count) => capitalized(&hold_state_text(HoldState::Held(count))).into(),
        RowHold::Saved(count) => format!(
            "A hold at {count} replicas is saved on it ({HPA_HELD}). Open it to see its range now"
        )
        .into(),
    })
}

/// The row's marker, with what holds it in its tooltip. `id` tells the row from any other of the
/// list.
pub(super) fn marker(id: &str, row: &Row, theme: &Theme) -> Option<AnyElement> {
    let tip = SharedString::from(row_tip(row)?);
    Some(tag(format!("held-{id}"), marker_text(row)?, tip, theme))
}

/// A short word beside a row's name, [`word_chars`] wide, that `tip` explains.
pub(super) fn tag(id: String, text: &'static str, tip: SharedString, theme: &Theme) -> AnyElement {
    div()
        .id(SharedString::from(id))
        .aria_label(tip.clone())
        .ml(px(MARKER_GAP))
        .w(crate::ui::text_size::at_base(
            word_chars(text) as f32 * CHAR_WIDTH - MARKER_GAP,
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

    use super::{DISRUPTING, NOT_PROTECTED, PROTECTED, marker_text, row_tip};

    /// The header's line and whether it is drawn as a warning.
    fn note(kind: &KindId, object: &Value) -> Option<(String, bool)> {
        super::note(kind, object).map(|note| (note.text, note.uncertain))
    }

    fn sure(text: &str) -> Option<(String, bool)> {
        Some((text.to_owned(), false))
    }

    fn unsure(text: &str) -> Option<(String, bool)> {
        Some((text.to_owned(), true))
    }

    fn node(labels: Value, annotations: Value) -> Value {
        json!({"metadata": {"name": "n", "labels": labels, "annotations": annotations}})
    }

    #[test]
    fn a_protected_karpenter_node_says_so() {
        let protected = node(
            json!({"karpenter.sh/nodepool": "default"}),
            json!({"karpenter.sh/do-not-disrupt": "true"}),
        );
        assert_eq!(note(&KindId::new("", "nodes"), &protected), sure(PROTECTED));
    }

    #[test]
    fn other_nodes_say_nothing() {
        let nodes = KindId::new("", "nodes");
        let unmanaged = node(json!({}), json!({"karpenter.sh/do-not-disrupt": "true"}));
        let unprotected = node(json!({"karpenter.sh/nodepool": "default"}), json!({}));
        for object in [unmanaged, unprotected] {
            assert_eq!(note(&nodes, &object), None, "{object}");
        }
    }

    // #1468: a value Karpenter ignores, and a node it has already chosen to disrupt, are said.
    #[test]
    fn a_node_says_what_protection_does_not_do() {
        let nodes = KindId::new("", "nodes");
        let pool = json!({"karpenter.sh/nodepool": "default"});
        let ignored = node(pool.clone(), json!({"karpenter.sh/do-not-disrupt": "yes"}));
        assert_eq!(note(&nodes, &ignored), unsure(NOT_PROTECTED));

        let disrupted = |labels: &Value, annotations: Value| {
            let mut object = node(labels.clone(), annotations);
            object["spec"] =
                json!({"taints": [{"key": "karpenter.sh/disrupted", "effect": "NoSchedule"}]});
            object
        };
        assert_eq!(
            note(&nodes, &disrupted(&pool, json!({}))),
            unsure(DISRUPTING)
        );
        let protected = json!({"karpenter.sh/do-not-disrupt": "true"});
        assert_eq!(
            note(&nodes, &disrupted(&pool, protected)),
            unsure(&format!("{DISRUPTING}. {PROTECTED}"))
        );
        assert_eq!(note(&nodes, &disrupted(&json!({}), json!({}))), None);
    }

    #[test]
    fn a_paused_or_held_scaled_object_says_so() {
        let scaled = KindId::new("keda.sh", "scaledobjects");
        let paused = json!({"metadata": {"annotations": {"autoscaling.keda.sh/paused": "true"}}});
        let held =
            json!({"metadata": {"annotations": {"autoscaling.keda.sh/paused-replicas": "3"}}});
        let scaling = json!({"metadata": {"annotations": {}}});
        assert_eq!(
            note(&scaled, &paused),
            sure("Paused at its current replicas")
        );
        assert_eq!(note(&scaled, &held), sure("Held at 3 replicas"));
        assert_eq!(note(&scaled, &scaling), None);
    }

    // #1468: KEDA's own word that it is paused, without an annotation, is said and told apart;
    // so is a pause whose effect depends on the KEDA version.
    #[test]
    fn a_scaled_object_says_what_is_uncertain_about_its_pause() {
        let scaled = KindId::new("keda.sh", "scaledobjects");
        let object = |annotations: Value, paused: &str| {
            json!({"metadata": {"annotations": annotations},
                   "status": {"conditions": [{"type": "Paused", "status": paused}]}})
        };
        assert_eq!(note(&scaled, &object(json!({}), "False")), None);
        assert_eq!(
            note(&scaled, &object(json!({}), "True")),
            unsure("KEDA reports it paused, but it has no paused or paused-replicas annotation")
        );
        let off = json!({"autoscaling.keda.sh/paused": "false"});
        let unclear = "Marked by a pause annotation that does not say for certain whether KEDA \
                       pauses it";
        assert_eq!(
            note(&scaled, &object(off.clone(), "False")),
            unsure(unclear)
        );
        assert_eq!(
            note(&scaled, &object(off, "True")),
            unsure(&format!("{unclear}; KEDA reports it paused"))
        );
        let held = json!({"autoscaling.keda.sh/paused-replicas": "3"});
        assert_eq!(
            note(&scaled, &object(held, "True")),
            sure("Held at 3 replicas")
        );
    }

    // #1468: an HPA's saved hold that can't be read is said, and one overridden since leads with
    // the range it scales in now.
    #[test]
    fn an_hpa_says_its_range_now_and_a_hold_it_cannot_read() {
        let hpas = KindId::new("autoscaling", "horizontalpodautoscalers");
        let hpa = |min: u32, max: u32, held: &str| {
            json!({"metadata": {"annotations": {"flint.dev/held-replicas": held}},
                   "spec": {"minReplicas": min, "maxReplicas": max}})
        };
        let saved = r#"{"minReplicas":2,"maxReplicas":10,"heldReplicas":3}"#;
        assert_eq!(
            note(&hpas, &hpa(3, 3, saved)),
            sure("Held at 3 replicas; Resume restores 2 to 10 replicas")
        );
        assert_eq!(
            note(&hpas, &hpa(1, 4, saved)),
            sure(
                "Its range is 1 to 4 replicas; its hold at 3 was overridden. Resume only removes \
                 the saved hold"
            )
        );
        let (text, uncertain) = note(&hpas, &hpa(1, 4, "three")).unwrap();
        assert!(text.starts_with("Marked by a saved hold"), "{text}");
        assert!(uncertain);
    }

    // #1468: what may not hold stands out in the header, and a plain hold does not.
    #[gpui_kit::test]
    fn an_uncertain_note_is_drawn_as_a_warning(cx: &mut gpui_kit::TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            let theme = gpui_kit::component::Theme::global(cx);
            let color = |uncertain| {
                let text = String::new();
                super::Note { text, uncertain }.color(theme)
            };
            assert_eq!(color(true), theme.warning);
            assert_eq!(color(false), theme.muted_foreground);
            assert_ne!(color(true), color(false));
        });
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
        assert_eq!(marker_text(&protected), Some("Protected"));
        assert_eq!(row_tip(&row(&[("karpenter.sh/nodepool", "default")])), None);
    }
    // #1468: "Held" and "Paused" are an autoscaler's words. A row of an HPA has no range to read,
    // so its marker does not claim the count is in force.
    #[test]
    fn an_autoscalers_marker_says_which_it_is() {
        let held = |text| row(&[(flint_core::autoscaler_hold::ROW_HELD_KEY, text)]);
        assert_eq!(marker_text(&held("paused")), Some("Paused"));
        assert_eq!(marker_text(&held("held:3")), Some("Held"));
        assert_eq!(marker_text(&held("saved:3")), Some("Hold saved"));
        assert_eq!(marker_text(&row(&[])), None);
        let tip = row_tip(&held("saved:3")).unwrap();
        assert!(tip.starts_with("A hold at 3 replicas is saved"), "{tip}");
    }
}
