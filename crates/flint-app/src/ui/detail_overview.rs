//! The detail pane's Overview: what the object is, and what is wrong with it. When something is
//! (a container, a condition, a Warning event), that evidence comes first, before the object's
//! identifiers, usage and labels.

use flint_core::conditions::{ConditionHealth, condition_health};
use flint_core::read::{event_count, event_time};
use flint_core::table::human_duration;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Icon, IconName, Sizable as _, StyledExt as _, Theme, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use k8s_openapi::api::core::v1::Event;

use super::super::list::tabular_figures;
use super::super::object::{Condition, ContainerHealth, Overview};
use super::super::object_links::ObjectLink;
use super::super::registry::{self, ToggleAnnotations, ToggleIdentifiers, ToggleLabels};
use super::super::text_size::at_base;
use super::links::Links;
use super::{DetailView, ring, timestamp_age, usage};

/// More labels than this start closed: they would push everything else out of view.
pub(super) const LABELS_OPEN: usize = 4;

/// How many Warning events come first. The Events section below has them all.
const FIRST_WARNINGS: usize = 3;

/// The width of the labels of the metadata lines, at the default text size: enough for the
/// longest, on one line.
const KEY_WIDTH: f32 = 132.;

/// What is wrong with an object, by index into its conditions and events.
#[derive(Debug, Default, PartialEq, Eq)]
struct Evidence {
    containers: bool,
    conditions: Vec<usize>,
    warnings: Vec<usize>,
}

impl Evidence {
    fn of(o: &Overview, events: &[Event]) -> Self {
        let indexes = |failing: &mut dyn Iterator<Item = (usize, bool)>| {
            failing.filter(|(_, bad)| *bad).map(|(i, _)| i).collect()
        };
        Evidence {
            containers: o
                .container_facts
                .iter()
                .any(|c| matches!(c.health(), ContainerHealth::Warning | ContainerHealth::Bad)),
            conditions: indexes(&mut o.conditions.iter().map(is_failing).enumerate()),
            warnings: indexes(&mut events.iter().map(is_warning).enumerate()),
        }
    }

    fn is_empty(&self) -> bool {
        !self.containers && self.conditions.is_empty() && self.warnings.is_empty()
    }
}

fn health_of(condition: &Condition) -> ConditionHealth {
    let reason = Some(condition.reason.as_str()).filter(|reason| !reason.is_empty());
    condition_health(&condition.type_, &condition.status, reason)
}

fn is_failing(condition: &Condition) -> bool {
    matches!(
        health_of(condition),
        ConditionHealth::Failing | ConditionHealth::Warning
    )
}

fn is_warning(event: &Event) -> bool {
    event.type_.as_deref() == Some("Warning")
}

/// The colour of a condition's dot and status: what [`condition_health`] says of it, the rule
/// the problem detectors use too.
fn condition_color(condition: &Condition, theme: &Theme) -> Hsla {
    match health_of(condition) {
        ConditionHealth::Healthy => theme.success,
        ConditionHealth::Warning => theme.warning,
        ConditionHealth::Failing => theme.danger,
        ConditionHealth::Neutral => theme.muted_foreground,
    }
}

impl DetailView {
    /// Whether the labels are shown.
    pub(super) fn labels_open(&self) -> bool {
        self.show_labels.unwrap_or(true)
    }

    pub(super) fn render_overview(
        &self,
        o: &Overview,
        links: &mut Links,
        theme: &Theme,
        cx: &App,
    ) -> impl IntoElement + use<> {
        let evidence = Evidence::of(o, &self.events.list);
        let failing = !evidence.is_empty();
        let mut body = v_flex().gap_3().p_3().pb_6();
        if failing {
            body = body
                .children(self.render_containers(o, theme))
                .children(self.render_conditions(
                    "Failing conditions",
                    o,
                    &evidence.conditions,
                    theme,
                ))
                .children(self.render_warnings(&evidence.warnings, theme));
        }
        body = body
            .child(self.render_metadata(o, links, theme, cx))
            .children(self.render_usage(o, theme))
            .child(self.render_pairs(
                "Labels",
                &o.labels,
                self.labels_open(),
                Box::new(ToggleLabels),
                theme,
            ))
            .child(self.render_pairs(
                "Annotations",
                &o.annotations,
                self.show_annotations,
                Box::new(ToggleAnnotations),
                theme,
            ))
            .children(render_owners(o, links, theme, cx))
            .children(
                o.secret
                    .as_ref()
                    .map(|secret| self.render_secret(secret, theme)),
            );
        let others: Vec<usize> = (0..o.conditions.len())
            .filter(|i| !evidence.conditions.contains(i))
            .collect();
        let title = if evidence.conditions.is_empty() {
            "Conditions"
        } else {
            "Other conditions"
        };
        if !failing {
            body = body.children(self.render_containers(o, theme));
        }
        body = body
            .children(self.render_conditions(title, o, &others, theme))
            .child(self.render_events(theme));
        div()
            .id("detail-overview")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.overview_scroll)
            .child(body)
    }

    /// What the object is, with what it runs on or acts on, and its identifiers behind a toggle.
    fn render_metadata(
        &self,
        o: &Overview,
        links: &mut Links,
        theme: &Theme,
        cx: &App,
    ) -> impl IntoElement + use<> {
        let now = self.age_reference();
        let ago = |at: &String| match timestamp_age(at, now) {
            Some(age) => format!("{at} ({age} ago)"),
            None => at.clone(),
        };
        // Names and identifiers are monospace.
        let mut meta = vec![("Name", o.name.clone(), true)];
        meta.extend(o.namespace.clone().map(|ns| ("Namespace", ns, true)));
        meta.push(("Kind", format!("{} ({})", o.kind, o.api_version), false));
        meta.extend(o.created.as_ref().map(|at| ("Created", ago(at), false)));
        let finalizers =
            (!o.finalizers.is_empty()).then(|| ("Finalizers", o.finalizers.join(", "), true));
        let mut identifiers = vec![
            ("UID", o.uid.clone(), true),
            ("Resource version", o.resource_version.clone(), true),
        ];
        identifiers.extend(o.generation.map(|g| ("Generation", g.to_string(), false)));
        match &o.deleting {
            // What holds up a deletion is not a detail.
            Some(at) => {
                meta.push(deletion(at, now));
                meta.extend(finalizers);
            }
            None => identifiers.extend(finalizers),
        }
        let first = meta.len();
        let rows = meta
            .into_iter()
            .enumerate()
            .map(|(i, (key, value, mono))| key_value(("meta", i), key, value, mono, theme));
        let related: Vec<AnyElement> = o
            .related
            .iter()
            .enumerate()
            .map(|(i, related)| {
                let link = links.link(&format!("related-{i}"), &related.link, theme, cx);
                key_row(("related", i), related.label, theme)
                    .child(link)
                    .children(kind_note(&related.link, related.label, theme))
                    .into_any_element()
            })
            .collect();
        let ips = o
            .pod_ips
            .clone()
            .map(|ips| key_value(("meta", first), "Pod IP", ips, true, theme));
        let open = self.show_identifiers;
        let content =
            v_flex()
                .children(rows)
                .children(related)
                .children(ips)
                .child(
                    h_flex()
                        .id("toggle-Details")
                        .gap_1()
                        .pt_1()
                        .cursor_pointer()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(chevron(open))
                        .child("Details")
                        .on_click(registry::on_click(ToggleIdentifiers))
                        .test_support(),
                )
                .when(open, |el| {
                    el.children(identifiers.into_iter().enumerate().map(
                        |(i, (key, value, mono))| {
                            key_value(("identifier", i), key, value, mono, theme)
                        },
                    ))
                });
        section("Metadata", None, content, theme)
    }

    fn render_usage(&self, o: &Overview, theme: &Theme) -> Option<AnyElement> {
        let content = match self.usage.panel(o.namespace.as_deref(), &o.name)? {
            usage::UsagePanel::Hint(hint) => div()
                .id("usage-hint")
                .text_sm()
                .text_color(theme.muted_foreground)
                .aria_label(hint.to_string())
                .child(hint.to_string())
                .test_support()
                .into_any_element(),
            usage::UsagePanel::Rings {
                cpu,
                memory,
                partial,
            } => v_flex()
                .gap_1()
                .child(
                    h_flex()
                        .gap_6()
                        .flex_wrap()
                        .child(usage_ring_block("usage-cpu", cpu, theme))
                        .child(usage_ring_block("usage-memory", memory, theme)),
                )
                .children(partial.map(|text| {
                    div()
                        .id("usage-partial")
                        .text_xs()
                        .text_color(theme.warning)
                        .aria_label(text.clone())
                        .child(text)
                        .test_support()
                }))
                .into_any_element(),
        };
        Some(section("Usage", None, content, theme))
    }

    fn render_containers(&self, o: &Overview, theme: &Theme) -> Option<AnyElement> {
        if o.container_facts.is_empty() {
            return None;
        }
        let containers = v_flex().gap_1p5().children(
            o.container_facts
                .iter()
                .enumerate()
                .map(|(i, c)| self.render_container(i, c, theme)),
        );
        let count = o.container_facts.len().to_string();
        Some(section("Containers", Some(count), containers, theme))
    }

    /// The conditions at `shown`, under `title`, the failing ones first; nothing without any.
    fn render_conditions(
        &self,
        title: &'static str,
        o: &Overview,
        shown: &[usize],
        theme: &Theme,
    ) -> Option<AnyElement> {
        if shown.is_empty() {
            return None;
        }
        let now = self.age_reference();
        let rows = shown.iter().map(|&i| {
            let c = &o.conditions[i];
            let color = self.status_color(condition_color(c, theme), theme);
            let age = timestamp_age(&c.last_transition, now);
            v_flex()
                .id(("condition", i))
                .gap_0p5()
                .child(
                    h_flex()
                        .gap_2()
                        .text_sm()
                        .child(super::super::theme::status_dot(color, true).flex_none())
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_semibold()
                                .child(c.type_.clone()),
                        )
                        .child(div().flex_none().text_color(color).child(c.status.clone()))
                        .when(!c.reason.is_empty(), |el| {
                            let reason = c.reason.clone();
                            el.child(
                                div()
                                    .id(("condition-reason", i))
                                    .min_w_0()
                                    .truncate()
                                    .text_color(theme.muted_foreground)
                                    .child(reason.clone())
                                    .tooltip(move |window, cx| {
                                        Tooltip::new(reason.clone()).build(window, cx)
                                    }),
                            )
                        })
                        .child(div().flex_1())
                        .children(age.map(|age| {
                            age_text(age, theme)
                                .id(("condition-age", i))
                                .flex_none()
                                .test_support()
                        })),
                )
                .when(!c.message.is_empty(), |el| {
                    el.child(
                        div()
                            .pl_3p5()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(c.message.clone()),
                    )
                })
        });
        let count = shown.len().to_string();
        let rows = v_flex().gap_1().children(rows);
        Some(section(title, Some(count), rows, theme))
    }

    /// The newest of the Warning events read, at `warnings`, for the top of a failing object.
    fn render_warnings(&self, warnings: &[usize], theme: &Theme) -> Option<AnyElement> {
        if warnings.is_empty() {
            return None;
        }
        let shown = &warnings[..warnings.len().min(FIRST_WARNINGS)];
        let (some, all) = (shown.len(), warnings.len());
        let count = self.events_count().map(|_| match self.events.truncated {
            // Which are the newest is not known: the server cuts by name.
            true => format!("{some} of {all}+"),
            false if some < all => format!("newest {some} of {all}"),
            false => some.to_string(),
        });
        let rows = v_flex()
            .gap_1()
            .children(self.render_events_note("warnings-note", theme))
            .children(
                shown
                    .iter()
                    .map(|&i| self.render_event(("warning", i), &self.events.list[i], theme)),
            );
        Some(section("Warning events", count, rows, theme))
    }

    /// Every related event, newest first.
    fn render_events(&self, theme: &Theme) -> impl IntoElement + use<> {
        let events = &self.events;
        let muted = |text: &'static str| div().text_color(theme.muted_foreground).child(text);
        let rows = v_flex()
            .gap_1()
            .children(self.render_events_note("events-note", theme))
            .when(self.events_count() == Some(0), |el| {
                el.child(muted("No recent events.").text_sm())
            })
            .children(
                events
                    .list
                    .iter()
                    .enumerate()
                    .map(|(i, event)| self.render_event(("event", i), event, theme)),
            )
            .when(events.truncated, |el| {
                el.child(
                    muted("There are more events than these, and newer ones may be missing.")
                        .id("events-truncated")
                        .text_xs()
                        .test_support(),
                )
            });
        let more = if events.truncated { "+" } else { "" };
        let count = self.events_count().map(|count| format!("{count}{more}"));
        section("Events", count, rows, theme)
    }

    fn render_events_note(&self, id: &'static str, theme: &Theme) -> Option<AnyElement> {
        let text = self.events_note()?;
        Some(
            div()
                .id(id)
                .text_xs()
                .text_color(theme.warning)
                .aria_label(text.clone())
                .child(text)
                .test_support()
                .into_any_element(),
        )
    }

    fn render_event(&self, id: (&'static str, usize), e: &Event, theme: &Theme) -> AnyElement {
        let color = if is_warning(e) {
            self.status_color(theme.warning, theme)
        } else {
            theme.muted_foreground
        };
        let age = event_time(e)
            .map(|t| human_duration(self.events_reference() - t.as_second()))
            .unwrap_or_default();
        let count = event_count(e).filter(|c| *c > 1).map(|c| format!("×{c}"));
        v_flex()
            .id(id)
            .gap_0p5()
            .child(
                h_flex()
                    .gap_2()
                    .text_sm()
                    .child(
                        div()
                            .text_color(color)
                            .child(e.type_.clone().unwrap_or_default()),
                    )
                    .child(
                        div()
                            .font_semibold()
                            .child(e.reason.clone().unwrap_or_default()),
                    )
                    .children(
                        count.map(|c| div().text_xs().text_color(theme.muted_foreground).child(c)),
                    )
                    .child(div().flex_1())
                    .child(age_text(age, theme)),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(e.message.clone().unwrap_or_default()),
            )
            .test_support()
            .into_any_element()
    }

    /// The object's name, cut in its middle when the header is short of room: the end of a
    /// generated name is what tells it from its siblings.
    pub(super) fn render_name(&self, theme: &Theme) -> impl IntoElement + use<> {
        let name = &self.object.name;
        let full: SharedString = match &self.object.namespace {
            Some(ns) => format!("{ns}/{name}").into(),
            None => name.clone().into(),
        };
        let (start, end) = split_name(name);
        h_flex()
            .id("detail-name")
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .text_sm()
            .font_semibold()
            .font_family(theme.mono_font_family.clone())
            .aria_label(name.clone())
            .child(div().min_w_0().truncate().child(start.to_owned()))
            .child(
                div()
                    .id("detail-name-end")
                    .flex_none()
                    .whitespace_nowrap()
                    .aria_label(end.to_owned())
                    .child(end.to_owned())
                    .test_support(),
            )
            .tooltip(move |window, cx| Tooltip::new(full.clone()).build(window, cx))
            .test_support()
    }
}

/// A name's start, which gives way when there is no room, and its end, which does not. A short
/// name is all end.
fn split_name(name: &str) -> (&str, &str) {
    /// A pod's own suffix and part of its ReplicaSet's.
    const END: usize = 10;
    /// The longest name that fits the header of the narrowest pane.
    const WHOLE: usize = 14;
    if name.chars().count() <= WHOLE {
        return ("", name);
    }
    let at = name
        .char_indices()
        .rev()
        .nth(END - 1)
        .map_or(0, |(at, _)| at);
    name.split_at(at)
}

fn render_owners(o: &Overview, links: &mut Links, theme: &Theme, cx: &App) -> Option<AnyElement> {
    if o.owners.is_empty() {
        return None;
    }
    let rows: Vec<Div> = o
        .owners
        .iter()
        .enumerate()
        .map(|(i, owner)| {
            let name = match &owner.link {
                Some(link) => links.link(&format!("owner-{i}"), link, theme, cx),
                None => div()
                    .min_w_0()
                    .truncate()
                    .font_family(theme.mono_font_family.clone())
                    .child(owner.name.clone())
                    .into_any_element(),
            };
            h_flex()
                .gap_2()
                .text_sm()
                .child(
                    div()
                        .flex_none()
                        .text_color(theme.muted_foreground)
                        .child(owner.kind.clone()),
                )
                .child(name)
                .when(owner.controller, |el| {
                    el.child(
                        div()
                            .flex_none()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("controller"),
                    )
                })
        })
        .collect();
    let count = o.owners.len().to_string();
    let rows = v_flex().gap_0p5().children(rows);
    Some(section("Owners", Some(count), rows, theme))
}

/// The kind of a related object, where its line's label does not say it.
fn kind_note(link: &ObjectLink, label: &str, theme: &Theme) -> Option<Div> {
    (!label.contains(&link.kind)).then(|| {
        div()
            .flex_none()
            .text_xs()
            .text_color(theme.muted_foreground)
            .child(super::super::object_links::shown(&link.kind))
    })
}

fn chevron(open: bool) -> Icon {
    Icon::new(if open {
        IconName::ChevronDown
    } else {
        IconName::ChevronRight
    })
    .xsmall()
}

/// The line of an object being deleted since or by `at`: the server sets the end of the time the
/// object has to stop, which is ahead at first.
fn deletion(at: &str, now: i64) -> (&'static str, String, bool) {
    let ahead = (at.parse::<k8s_openapi::jiff::Timestamp>().ok())
        .map(|at| at.as_second() - now)
        .filter(|ahead| *ahead > 0);
    match (ahead, timestamp_age(at, now)) {
        (Some(ahead), _) => (
            "Deleting by",
            format!("{at} (in {})", human_duration(ahead)),
            false,
        ),
        (None, Some(age)) => ("Deleting since", format!("{at} ({age} ago)"), false),
        (None, None) => ("Deleting since", at.to_owned(), false),
    }
}

fn age_text(age: String, theme: &Theme) -> Div {
    div()
        .text_xs()
        .font_features(tabular_figures())
        .text_color(theme.muted_foreground)
        .child(age)
}

/// A titled block of the Overview, with what its heading counts.
pub(super) fn section(
    title: &'static str,
    count: Option<String>,
    content: impl IntoElement,
    theme: &Theme,
) -> AnyElement {
    let heading = match count {
        Some(count) => format!("{} ({count})", title.to_uppercase()),
        None => title.to_uppercase(),
    };
    v_flex()
        .id(SharedString::from(format!("section-{title}")))
        .gap_1p5()
        .aria_label(heading.clone())
        .child(
            div()
                .text_xs()
                .font_semibold()
                .text_color(theme.muted_foreground)
                .child(heading),
        )
        .child(content)
        .test_support()
        .into_any_element()
}

/// One metric of the Usage section: its ring, if there is something to compare the use with, and
/// the exact amounts and shares.
fn usage_ring_block(id: &'static str, ring: usage::UsageRing, theme: &Theme) -> impl IntoElement {
    let usage::UsageRing {
        label,
        spec,
        center,
        lines,
    } = ring;
    h_flex()
        .id(id)
        .gap_3()
        .items_center()
        .children(spec.map(|spec| ring::usage_ring(label, spec, center, theme)))
        .child(
            v_flex()
                .gap_0p5()
                .text_sm()
                .child(div().font_semibold().child(label))
                .children(lines.into_iter().map(|line| {
                    div()
                        .font_features(tabular_figures())
                        .text_color(theme.muted_foreground)
                        .child(line)
                })),
        )
}

/// The start of one metadata line: its label, on one line at every text size.
fn key_row(id: (&'static str, usize), key: &str, theme: &Theme) -> Stateful<Div> {
    h_flex().id(id).min_h(at_base(22.)).gap_2().text_sm().child(
        div()
            .w(at_base(KEY_WIDTH))
            .flex_none()
            .whitespace_nowrap()
            .text_color(theme.muted_foreground)
            .child(key.to_owned()),
    )
}

/// One metadata line; `mono` for names and identifiers.
fn key_value(
    id: (&'static str, usize),
    key: &str,
    value: String,
    mono: bool,
    theme: &Theme,
) -> AnyElement {
    let full = value.clone();
    let says = format!("{key}: {value}");
    key_row(id, key, theme)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .font_features(tabular_figures())
                .when(mono, |el| el.font_family(theme.mono_font_family.clone()))
                .child(value),
        )
        .aria_label(says)
        .tooltip(move |window, cx| Tooltip::new(full.clone()).build(window, cx))
        .test_support()
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use gpui_kit::component::ActiveTheme as _;
    use serde_json::{Value, json};

    use k8s_openapi::api::core::v1::Event;

    use super::super::super::object::{self, Condition};
    use super::{Evidence, condition_color, split_name};

    fn condition(type_: &str, status: &str, reason: &str) -> Condition {
        Condition {
            type_: type_.into(),
            status: status.into(),
            reason: reason.into(),
            message: String::new(),
            last_transition: String::new(),
        }
    }

    #[gpui_kit::test]
    fn condition_colours_follow_the_shared_rule(cx: &mut gpui_kit::TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            let theme = cx.theme();
            let color = |type_, status| condition_color(&condition(type_, status, ""), theme);
            assert_eq!(color("Fallback", "True"), theme.danger);
            assert_eq!(color("Fallback", "False"), theme.success);
            for type_ in [
                "Paused",
                "Drifted",
                "Consolidatable",
                "Active",
                "SomethingNew",
            ] {
                for status in ["True", "False"] {
                    let drawn = color(type_, status);
                    assert_eq!(drawn, theme.muted_foreground, "{type_} {status}");
                }
            }
            let limited =
                |reason| condition_color(&condition("ScalingLimited", "True", reason), theme);
            assert_eq!(limited("TooFewReplicas"), theme.muted_foreground);
            assert_eq!(limited("TooManyReplicas"), theme.warning);
        });
    }

    // covers #1455: a container, a condition or a Warning event is evidence, each found by the
    // rule that colours it.
    #[test]
    fn evidence_is_what_is_wrong_and_nothing_else() {
        let pod = |state: Value, ready: &str| {
            object::overview(
                &json!({"kind": "Pod",
                    "spec": {"containers": [{"name": "app", "image": "a"}]},
                    "status": {
                        "conditions": [{"type": "PodScheduled", "status": "True"},
                                       {"type": "Ready", "status": ready}],
                        "containerStatuses": [{"name": "app", "ready": ready == "True",
                                               "state": state}]}}),
                false,
            )
        };
        let event = |type_: &str| Event {
            type_: Some(type_.into()),
            ..Default::default()
        };
        let healthy = pod(json!({"running": {}}), "True");
        assert!(Evidence::of(&healthy, &[event("Normal")]).is_empty());
        let warned = Evidence::of(&healthy, &[event("Normal"), event("Warning")]);
        assert_eq!(warned.warnings, [1]);
        assert!(!warned.containers && warned.conditions.is_empty());
        let crashing = pod(json!({"waiting": {"reason": "CrashLoopBackOff"}}), "False");
        let found = Evidence::of(&crashing, &[]);
        assert!(found.containers);
        assert_eq!(found.conditions, [1]);
    }

    // covers #1455: a pod that did its work is not ready, which is no evidence of trouble.
    #[test]
    fn a_finished_pod_has_no_evidence() {
        let done = |reason: &str, exit: i64| {
            object::overview(
                &json!({"kind": "Pod",
                    "spec": {"containers": [{"name": "app", "image": "a"}]},
                    "status": {
                        "phase": "Succeeded",
                        "conditions": [
                            {"type": "Ready", "status": "False", "reason": reason},
                            {"type": "ContainersReady", "status": "False", "reason": reason},
                            {"type": "PodReadyToStartContainers", "status": "False",
                             "reason": "PodSandboxNotReady"}],
                        "containerStatuses": [{"name": "app", "ready": false,
                            "state": {"terminated": {"exitCode": exit}}}]}}),
                false,
            )
        };
        assert!(Evidence::of(&done("PodCompleted", 0), &[]).is_empty());
        assert!(!Evidence::of(&done("PodFailed", 1), &[]).is_empty());
    }

    // covers #1455: a deletion's time is ahead while the object may still stop on its own.
    #[test]
    fn a_deletion_ahead_is_not_dated_back() {
        let at = "2026-01-01T00:00:30Z";
        let now = |time: &str| {
            time.parse::<k8s_openapi::jiff::Timestamp>()
                .unwrap()
                .as_second()
        };
        let line = |time| {
            let (key, value, _) = deletion(at, now(time));
            format!("{key}: {value}")
        };
        assert_eq!(
            line("2026-01-01T00:00:05Z"),
            format!("Deleting by: {at} (in 25s)")
        );
        assert_eq!(
            line("2026-01-01T00:01:00Z"),
            format!("Deleting since: {at} (30s ago)")
        );
    }

    #[test]
    fn a_long_name_keeps_the_end_that_tells_it_apart() {
        assert_eq!(split_name("web"), ("", "web"));
        let (start, end) = split_name("web-69c6f74b8b-qv4xv");
        assert_eq!((start, end), ("web-69c6f7", "4b8b-qv4xv"));
        assert_ne!(end, split_name("web-69c6f74b8b-x4gss").1);
        let (start, end) = split_name("ééééééééééééééééé");
        assert_eq!((start.chars().count(), end.chars().count()), (7, 10));
    }
}
