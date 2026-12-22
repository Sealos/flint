//! The notices of writes that did not end well (#1416): a rollout that failed, got stuck or could
//! not be followed to its end, and a change the cluster stored otherwise than confirmed.
//!
//! A write that went through says so for a few seconds ([`super::write_confirm`]). These stay, a
//! row each in the stack of the followed rollouts ([`super::write_follow`]) of every window, until
//! they are dismissed or the same object is written again: a later write, of this or another
//! cluster, neither replaces nor covers them. Each row opens its object on its cluster, only on
//! the server it was written on. Nothing here sends a request.

use std::collections::BTreeMap;

use flint_core::write::WriteTarget;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::Button;
use gpui_kit::component::{Sizable as _, Theme, h_flex};
use gpui_kit::*;

use super::notice::stacked_notice_with;
use super::registry::{self, DismissWriteNotice, OpenObject, OpenWriteNotice};
use super::resource_actions::WriteKey;
use super::write_confirm::Tone;
use super::write_follow::kind_word;

/// The object a write was made to, and the server its cluster was at then.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::ui) struct Written {
    pub key: WriteKey,
    pub server: Option<String>,
}

impl Written {
    pub(in crate::ui) fn of(target: &WriteTarget) -> Self {
        Written {
            key: WriteKey::of(target),
            server: target.server.clone(),
        }
    }

    /// "Deployment demo/web on prod", for its controls to name.
    fn named(&self) -> String {
        format!("{} {}", kind_word(self.key.kind()), self.key.named())
    }
}

/// One write that did not end well.
struct Kept {
    written: Written,
    text: String,
    tone: Tone,
}

/// The notices kept now, for every window, oldest first.
#[derive(Default)]
struct WriteNotices {
    next: u64,
    kept: BTreeMap<u64, Kept>,
}

impl Global for WriteNotices {}

/// Keeps `text`, how the write to `written` ended, until it is dismissed or that object is
/// written again. It replaces an earlier notice of the same object.
pub(in crate::ui) fn keep(written: &Written, text: String, tone: Tone, cx: &mut App) {
    let kept = Kept {
        text: format!("{}: {text}", kind_word(written.key.kind())),
        written: written.clone(),
        tone,
    };
    cx.update_default_global::<WriteNotices, _>(|notices, _| {
        notices
            .kept
            .retain(|_, k| k.written.key != kept.written.key);
        notices.next += 1;
        notices.kept.insert(notices.next, kept);
    });
    cx.refresh_windows();
}

/// Takes down the notice of `key`: it was written again.
pub(in crate::ui) fn written_again(key: &WriteKey, cx: &mut App) {
    remove_where(|_, kept| kept.written.key == *key, cx);
}

/// Takes down notice `id` (its row's Dismiss), in every window.
pub(in crate::ui) fn dismiss(id: u64, cx: &mut App) {
    remove_where(|kept, _| kept == id, cx);
}

fn remove_where(gone: impl Fn(u64, &Kept) -> bool, cx: &mut App) {
    let removed = cx.update_default_global::<WriteNotices, _>(|notices, _| {
        let before = notices.kept.len();
        notices.kept.retain(|id, kept| !gone(*id, kept));
        notices.kept.len() != before
    });
    if removed {
        cx.refresh_windows();
    }
}

/// Whether a notice is kept now.
pub(in crate::ui) fn any(cx: &App) -> bool {
    cx.try_global::<WriteNotices>()
        .is_some_and(|notices| !notices.kept.is_empty())
}

/// The object notice `id` is about, on its cluster and the server it was written on.
pub(in crate::ui) fn object(id: u64, cx: &App) -> Option<OpenObject> {
    let written = &cx.try_global::<WriteNotices>()?.kept.get(&id)?.written;
    Some(written.key.open_object(written.server.clone()))
}

/// The rows of the notices kept now, the newest first, each with Open and Dismiss.
pub(in crate::ui) fn rows(theme: &Theme, cx: &App) -> Vec<AnyElement> {
    let Some(notices) = cx.try_global::<WriteNotices>() else {
        return Vec::new();
    };
    notices
        .kept
        .iter()
        .rev()
        .map(|(id, kept)| {
            let id = *id;
            let named = kept.written.named();
            let controls = h_flex()
                .gap_1()
                .child(
                    Button::new(("write-notice-open", id))
                        .label("Open")
                        .accessibility_label(format!("Open {named}"))
                        .xsmall()
                        .on_click(registry::on_click(OpenWriteNotice { id })),
                )
                .child(
                    Button::new(("write-notice-dismiss", id))
                        .label("Dismiss")
                        .accessibility_label(format!("Dismiss the notice about {named}"))
                        .xsmall()
                        .on_click(registry::on_click(DismissWriteNotice { id })),
                );
            stacked_notice_with(
                ("write-notice", id),
                kept.text.clone(),
                kept.tone.color(theme),
                controls,
            )
            .aria_label(kept.text.clone())
            .test_support()
            .into_any_element()
        })
        .collect()
}

/// What each notice kept now says, the newest first, with its id.
#[cfg(test)]
pub(in crate::ui) fn kept(cx: &App) -> Vec<(u64, String)> {
    cx.try_global::<WriteNotices>().map_or_else(Vec::new, |n| {
        n.kept
            .iter()
            .rev()
            .map(|(id, kept)| (*id, kept.text.clone()))
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use flint_core::KindId;
    use gpui_kit::TestAppContext;

    use super::{Tone, WriteKey, Written, any, dismiss, keep, kept, object, written_again};

    fn written(cluster: &str, plural: &str) -> Written {
        Written {
            key: WriteKey::new(cluster, &KindId::new("apps", plural), Some("demo"), "web"),
            server: Some(format!("https://{cluster}.example.invalid")),
        }
    }

    // covers #1416: each cluster's and kind's object keeps its own notice until it is dismissed
    // or that object is written again; a newer one of the same object replaces it.
    #[gpui_kit::test]
    fn a_notice_goes_only_when_dismissed_or_written_again(cx: &mut TestAppContext) {
        cx.update(|cx| {
            assert!(!any(cx));
            let prod = written("prod", "deployments");
            let qa = written("qa", "deployments");
            let set = written("prod", "statefulsets");
            for (at, tone) in [
                (&prod, Tone::Failed),
                (&qa, Tone::Warning),
                (&set, Tone::Failed),
            ] {
                keep(at, "first".to_owned(), tone, cx);
            }
            keep(&prod, "second".to_owned(), Tone::Warning, cx);
            let texts = |cx: &gpui_kit::App| -> Vec<String> {
                kept(cx).into_iter().map(|(_, text)| text).collect()
            };
            assert_eq!(
                texts(cx),
                [
                    "Deployment: second",
                    "StatefulSet: first",
                    "Deployment: first"
                ]
            );
            let (id, _) = kept(cx)[0];
            let open = object(id, cx).expect("the object of a kept notice");
            assert_eq!(
                (open.cluster.as_deref(), open.server.as_deref()),
                (Some("prod"), Some("https://prod.example.invalid"))
            );
            assert_eq!(
                (open.kind.as_str(), open.namespace.as_deref(), &*open.name),
                ("deployments.apps", Some("demo"), "web")
            );

            written_again(&qa.key, cx);
            assert_eq!(texts(cx), ["Deployment: second", "StatefulSet: first"]);
            dismiss(id, cx);
            assert_eq!(texts(cx), ["StatefulSet: first"]);
            assert_eq!(object(id, cx), None);
        });
    }

    // covers #1416: a row's controls name the kind, the object and its cluster.
    #[test]
    fn controls_name_the_object_and_its_cluster() {
        assert_eq!(
            written("prod", "deployments").named(),
            "Deployment demo/web on prod"
        );
    }
}
