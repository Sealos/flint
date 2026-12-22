//! What is paused, held or protected on a cluster, as its card and its overview count it.
//!
//! A hold is someone's choice, not a problem (UP-133, UP-137): its counts are drawn in the text's
//! own colour, apart from the problem counts, and hidden at zero. A kind that could not be read is
//! named, so that nothing held there is not read as nothing held.

use std::sync::Arc;

use flint_core::held::{HeldKind, HeldObjects, HeldRead};
use flint_core::problems::Scaler;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::Button;
use gpui_kit::component::{Sizable as _, Theme, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use serde::{Deserialize, Deserializer, de};

use super::super::focus::Reveals;
use super::super::list::{CountedObjects, FoundBy, ObjectFilter};
use super::super::registry;
use super::{CATEGORY_NAMES, ProblemList, SHORT_WORKLOAD_KINDS};

/// The name of the held count among the counts a card opens ([`COUNT_NAMES`]).
pub(in crate::ui) const HELD: &str = "held";

/// The kinds a held count opens, by [`HeldKind::ALL`].
pub(in crate::ui) const HELD_KINDS: [&str; HeldKind::ALL.len()] = [
    list_kind(HeldKind::ALL[0]),
    list_kind(HeldKind::ALL[1]),
    list_kind(HeldKind::ALL[2]),
];

/// Every count a card opens: the problem categories, then [`HELD`].
pub(in crate::ui) const COUNT_NAMES: [&str; CATEGORY_NAMES.len() + 1] = {
    let mut names = [HELD; CATEGORY_NAMES.len() + 1];
    let mut at = 0;
    while at < CATEGORY_NAMES.len() {
        names[at] = CATEGORY_NAMES[at];
        at += 1;
    }
    names
};

/// The kinds a count that spans several opens one of.
pub(in crate::ui) const COUNT_KINDS: [&str; 6] = [
    SHORT_WORKLOAD_KINDS[0],
    SHORT_WORKLOAD_KINDS[1],
    SHORT_WORKLOAD_KINDS[2],
    HELD_KINDS[0],
    HELD_KINDS[1],
    HELD_KINDS[2],
];

const fn list_kind(kind: HeldKind) -> &'static str {
    match kind {
        HeldKind::ScaledObjects => Scaler::Keda.qualified_plural(),
        HeldKind::Hpas => Scaler::Hpa.qualified_plural(),
        HeldKind::Nodes => "nodes",
    }
}

/// What its count is called.
const fn label(kind: HeldKind) -> &'static str {
    match kind {
        HeldKind::ScaledObjects => "Paused or held ScaledObjects",
        HeldKind::Hpas => "Held HPAs",
        HeldKind::Nodes => "Protected nodes",
    }
}

/// What the list it opens says it shows.
const fn list_label(kind: HeldKind) -> &'static str {
    match kind {
        HeldKind::ScaledObjects => "paused or held ScaledObjects",
        HeldKind::Hpas => "held HPAs",
        HeldKind::Nodes => "protected nodes",
    }
}

const fn plural(kind: HeldKind) -> &'static str {
    match kind {
        HeldKind::ScaledObjects => "ScaledObjects",
        HeldKind::Hpas => "HPAs",
        HeldKind::Nodes => "nodes",
    }
}

/// One count: at least one held object of a kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::ui) struct HeldCount {
    /// As a count's action names it, from [`HELD_KINDS`].
    pub kind: &'static str,
    pub label: &'static str,
    /// The same inside a sentence.
    pub name: &'static str,
    pub count: usize,
}

/// The kinds of `held` with something held.
pub(in crate::ui) fn counts(held: &HeldObjects) -> impl Iterator<Item = HeldCount> + '_ {
    HeldKind::ALL
        .into_iter()
        .filter_map(|kind| match held.get(kind) {
            HeldRead::Known(objects) if !objects.is_empty() => Some(HeldCount {
                kind: list_kind(kind),
                label: label(kind),
                name: list_label(kind),
                count: objects.len(),
            }),
            _ => None,
        })
}

/// Names the kinds that could not be read, if any: something may be held there.
pub(in crate::ui) fn unchecked(held: &HeldObjects) -> Option<String> {
    let kinds: Vec<&str> = HeldKind::ALL
        .into_iter()
        .filter(|kind| *held.get(*kind) == HeldRead::Unchecked)
        .map(plural)
        .collect();
    (!kinds.is_empty()).then(|| format!("Holds could not be checked: {}.", kinds.join(", ")))
}

/// Whether every kind of `held` was read.
pub(in crate::ui) fn all_known(held: &HeldObjects) -> bool {
    HeldKind::ALL
        .into_iter()
        .all(|kind| matches!(held.get(kind), HeldRead::Known(_)))
}

/// What several clusters hold together: "held HPAs: 2, protected nodes: 1". `None` for nothing.
pub(in crate::ui) fn sum<'a>(
    clusters: impl IntoIterator<Item = &'a HeldObjects>,
) -> Option<String> {
    let mut sums: Vec<HeldCount> = Vec::new();
    for held in clusters {
        for one in counts(held) {
            match sums.iter_mut().find(|sum| sum.kind == one.kind) {
                Some(sum) => sum.count += one.count,
                None => sums.push(one),
            }
        }
    }
    let said: Vec<String> = sums
        .iter()
        .map(|sum| format!("{}: {}", sum.name, sum.count))
        .collect();
    (!said.is_empty()).then(|| said.join(", "))
}

/// Both in one line, for a card's description. `None` when there is nothing to say.
pub(in crate::ui) fn description(held: &HeldObjects) -> Option<String> {
    let said: Vec<String> = counts(held)
        .map(|held| format!("{}: {}", held.label, held.count))
        .chain(unchecked(held))
        .collect();
    (!said.is_empty()).then(|| said.join(", "))
}

/// The list the count of `kind` opens: exactly the objects it counted.
pub(in crate::ui) fn list(held: &HeldObjects, kind: &str) -> Option<ProblemList> {
    let kind = HeldKind::ALL
        .into_iter()
        .find(|held| list_kind(*held) == kind)?;
    let HeldRead::Known(held) = held.get(kind) else {
        return None;
    };
    if held.is_empty() {
        return None;
    }
    let mut objects = CountedObjects::default();
    for object in held {
        objects.insert(
            object.namespace.as_deref(),
            &object.name,
            object.uid.as_deref(),
        );
    }
    Some(ProblemList {
        kind: list_kind(kind),
        filter: ObjectFilter {
            found_by: FoundBy::Held,
            label: list_label(kind).to_owned(),
            objects: Arc::new(objects),
        },
    })
}

/// Open the held objects of one kind from the cluster overview.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = dashboard, no_json)]
pub struct OpenHeldObjects {
    pub kind: &'static str,
}

/// The registry probes an action with its default.
impl Default for OpenHeldObjects {
    fn default() -> Self {
        Self {
            kind: HELD_KINDS[0],
        }
    }
}

impl<'de> Deserialize<'de> for OpenHeldObjects {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            kind: String,
        }
        let args = Args::deserialize(deserializer)?;
        HELD_KINDS
            .into_iter()
            .find(|kind| *kind == args.kind)
            .map(|kind| Self { kind })
            .ok_or_else(|| de::Error::custom(format!("unknown kind {:?}", args.kind)))
    }
}

/// The line that names the kinds that could not be read.
pub(super) fn unchecked_note(id: String, held: &HeldObjects, theme: &Theme) -> Option<AnyElement> {
    let text = unchecked(held)?;
    Some(
        div()
            .id(SharedString::from(id))
            .aria_label(text.clone())
            .text_xs()
            .text_color(theme.muted_foreground)
            .child(text)
            .test_support()
            .into_any_element(),
    )
}

/// The overview's section: one button per kind with something held. `None` with nothing held and
/// every kind read.
pub(super) fn section(
    held: &HeldObjects,
    focus: &FocusHandle,
    theme: &Theme,
    reveals: &mut Reveals<'_>,
    cx: &App,
) -> Option<AnyElement> {
    let counts: Vec<HeldCount> = counts(held).collect();
    let note = unchecked_note("dashboard-held-unchecked".to_owned(), held, theme);
    if counts.is_empty() && note.is_none() {
        return None;
    }
    let buttons: Vec<_> = counts
        .into_iter()
        .map(
            |HeldCount {
                 kind, label, count, ..
             }| {
                let text = format!("{label}: {count}");
                let button = Button::new(SharedString::from(format!("dashboard-held-{kind}")))
                    .accessibility_label(format!("{text}. Open the list"))
                    .outline()
                    .small()
                    .label(text)
                    .on_click(registry::on_click_in(
                        focus.clone(),
                        OpenHeldObjects { kind },
                    ));
                reveals.block(format!("held-{kind}"), button, cx)
            },
        )
        .collect();
    Some(
        v_flex()
            .id("dashboard-held")
            .gap_2()
            .w_full()
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.muted_foreground)
                    .child("Held in place"),
            )
            .when(!buttons.is_empty(), |el| {
                el.child(h_flex().flex_wrap().gap_2().children(buttons))
            })
            .children(note)
            .test_support()
            .into_any_element(),
    )
}

#[cfg(test)]
pub(in crate::ui) mod tests {
    use flint_core::held::HeldObject;

    use super::{
        HELD_KINDS, HeldKind, HeldObjects, HeldRead, counts, description, list, unchecked,
    };

    /// `counts` held objects of each kind, by [`HeldKind::ALL`]; `None` could not be read.
    pub(in crate::ui) fn held(counts: [Option<usize>; 3]) -> HeldObjects {
        HeldObjects::from_fn(|kind| match counts[kind as usize] {
            None => HeldRead::Unchecked,
            Some(count) => HeldRead::Known(
                (0..count)
                    .map(|at| HeldObject {
                        namespace: (kind != HeldKind::Nodes).then(|| "demo".to_owned()),
                        name: format!("held-{at}"),
                        uid: Some(format!("uid-{at}")),
                    })
                    .collect(),
            ),
        })
    }

    #[test]
    fn a_count_is_hidden_at_zero_and_while_nothing_was_read() {
        assert_eq!(description(&held([Some(0); 3])), None);
        assert_eq!(description(&HeldObjects::default()), None);
        let some = held([Some(2), Some(0), Some(1)]);
        let shown: Vec<_> = counts(&some).map(|c| (c.kind, c.count)).collect();
        assert_eq!(shown, [(HELD_KINDS[0], 2), (HELD_KINDS[2], 1)]);
        assert_eq!(unchecked(&some), None);
    }

    #[test]
    fn a_kind_that_could_not_be_read_is_named() {
        let some = held([None, None, Some(1)]);
        assert_eq!(
            description(&some).unwrap(),
            "Protected nodes: 1, Holds could not be checked: ScaledObjects, HPAs."
        );
        assert!(list(&some, HELD_KINDS[0]).is_none());
    }

    #[test]
    fn several_clusters_add_up_by_kind() {
        let (a, b) = (
            held([Some(0), Some(1), Some(2)]),
            held([Some(0), Some(3), None]),
        );
        assert_eq!(
            super::sum([&a, &b]).as_deref(),
            Some("held HPAs: 4, protected nodes: 2")
        );
        assert_eq!(super::sum([&held([Some(0); 3])]), None);
        assert!(super::all_known(&a) && !super::all_known(&b));
    }

    #[test]
    fn a_count_opens_exactly_what_it_counted() {
        let list = list(&held([Some(0), Some(3), Some(0)]), HELD_KINDS[1]).unwrap();
        assert_eq!(list.filter.objects.len(), 3);
        assert_eq!(list.filter.label, "held HPAs");
    }
}
