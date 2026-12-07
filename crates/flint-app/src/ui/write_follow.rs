//! Following a confirmed write's rollout in the strips over the dock (#1073).
//!
//! After a scale, a restart or an applied edit of a workload, the confirmation
//! ([`super::write_confirm`]) hands its write here: while the rollout is followed it is a line of
//! the following strip, which says where it stands and offers Stop; once it ends, the write's done
//! notice says how. Following only reads ([`flint_core::rollout_follow`]): stopping it, closing
//! its window or writing the same object again sends nothing to the cluster.
//!
//! Active follows are kept apart from the done notice, so a newer write's progress is never
//! hidden by an older one's end. A newer write of the same object ends the older follow, which
//! then says nothing: its rollout is the newer write's now.

use std::collections::BTreeMap;

use flint_core::WriteRefusal;
use flint_core::display::single_line;
use flint_core::rollout_follow::{RolloutEnd, RolloutFailure, RolloutFollow};
use flint_core::write::{WriteError, WriteOutcome};
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::Button;
use gpui_kit::component::{Sizable as _, Theme};
use gpui_kit::*;

use super::notice::notice_with;
use super::registry::{self, StopFollowingRollouts};
use super::resource_actions::WriteKey;
use super::write_confirm::{DONE_SHOWN, FAILED_SHOWN, Tone, show};

/// How often a followed rollout checks that it is still followed and its window still open,
/// between reads.
const CHECK_EVERY: std::time::Duration = std::time::Duration::from_millis(500);

/// What a write's line says once the write went through, until its rollout is first read.
const FOLLOWING: &str = "Following the rollout…";

/// The rollouts followed now, in every window, oldest first.
#[derive(Default)]
struct Follows {
    next: u64,
    active: BTreeMap<u64, Active>,
}

impl Global for Follows {}

/// One rollout followed now.
struct Active {
    key: WriteKey,
    text: String,
}

/// A follow started for a write: which line is its, and what the write did.
pub(in crate::ui) struct Followed {
    id: u64,
    done: String,
}

/// Starts the line of a write to `key` that did `done`, whose rollout is followed from now on.
pub(in crate::ui) fn start(key: WriteKey, done: String, cx: &mut App) -> Followed {
    let text = format!("{done} {FOLLOWING}");
    let id = cx.update_default_global::<Follows, _>(|follows, _| {
        follows.next += 1;
        follows.active.insert(follows.next, Active { key, text });
        follows.next
    });
    cx.refresh_windows();
    Followed { id, done }
}

/// Ends every follow of `key`, saying nothing: a newer write of it is about to run.
pub(in crate::ui) fn stop_object(key: &WriteKey, cx: &mut App) {
    remove_where(|active| active.key == *key, cx);
}

/// Ends every follow, saying nothing (the Stop control). Their reads stop at their next check.
pub(in crate::ui) fn stop_all(cx: &mut App) {
    remove_where(|_| true, cx);
}

/// Whether any rollout is followed now.
pub(in crate::ui) fn is_following(cx: &App) -> bool {
    cx.try_global::<Follows>()
        .is_some_and(|follows| !follows.active.is_empty())
}

fn remove_where(gone: impl Fn(&Active) -> bool, cx: &mut App) {
    let removed = cx.update_default_global::<Follows, _>(|follows, _| {
        let before = follows.active.len();
        follows.active.retain(|_, active| !gone(active));
        follows.active.len() != before
    });
    if removed {
        cx.refresh_windows();
    }
}

fn is_active(id: u64, cx: &App) -> bool {
    cx.try_global::<Follows>()
        .is_some_and(|follows| follows.active.contains_key(&id))
}

/// Takes `id`'s line down, saying whether it was still there.
fn take(id: u64, cx: &mut App) -> bool {
    let taken =
        cx.update_default_global::<Follows, _>(|follows, _| follows.active.remove(&id).is_some());
    if taken {
        cx.refresh_windows();
    }
    taken
}

/// Tells `followed`'s line where its rollout stands, if it is still followed.
fn say_rolling(followed: &Followed, at: &str, cx: &mut App) {
    let text = rolling_text(&followed.done, at);
    let changed = cx.update_default_global::<Follows, _>(|follows, _| {
        match follows.active.get_mut(&followed.id) {
            Some(active) => {
                active.text = text;
                true
            }
            None => false,
        }
    });
    if changed {
        cx.refresh_windows();
    }
}

/// Takes `followed`'s line down and, if it was still followed, says how its rollout ended in
/// the done notice.
fn say_followed(followed: &Followed, end: &RolloutEnd, cx: &mut App) {
    if !take(followed.id, cx) {
        return;
    }
    if let Some((text, tone)) = followed_text(&followed.done, end) {
        let shown_for = match tone {
            Tone::Done | Tone::Stopped => DONE_SHOWN,
            _ => FAILED_SHOWN,
        };
        show(text, tone, Some(shown_for), cx);
    }
}

/// What a follow hears.
enum Heard {
    /// Where the rollout stands now.
    Now(String),
    Ended(RolloutEnd),
    /// Time to check that it is still followed, and its window still open.
    Check,
}

/// Follows `follow`'s rollout of the write that answered `outcome`, on `followed`'s line, then
/// says how it ended. Stop, a newer write of the object, or closing `window` stops it: its reads
/// stop with it, and nothing more is said.
pub(in crate::ui) async fn follow_rollout(
    cx: &mut AsyncApp,
    follow: RolloutFollow,
    outcome: WriteOutcome,
    followed: Followed,
    window: Option<AnyWindowHandle>,
) {
    let (tell, heard) = async_channel::unbounded();
    let now = tell.clone();
    let following = follow.follow(&outcome, move |at: &str| {
        let _ = now.try_send(Heard::Now(at.to_owned()));
    });
    let ended = tell.clone();
    // Dropped (which stops the follow's reads) once this returns.
    let _follow = cx.background_spawn(async move {
        let _ = ended.send(Heard::Ended(following.await)).await;
    });
    let executor = cx.background_executor().clone();
    let _checks = cx.background_spawn(async move {
        loop {
            executor.timer(CHECK_EVERY).await;
            if tell.send(Heard::Check).await.is_err() {
                return;
            }
        }
    });
    while let Ok(heard) = heard.recv().await {
        if !cx.update(|cx| is_active(followed.id, cx)) {
            return;
        }
        let open = window.is_none_or(|window| cx.update_window(window, |_, _, _| ()).is_ok());
        if !open {
            cx.update(|cx| take(followed.id, cx));
            return;
        }
        match heard {
            Heard::Now(at) => cx.update(|cx| say_rolling(&followed, &at, cx)),
            Heard::Ended(end) => {
                cx.update(|cx| say_followed(&followed, &end, cx));
                return;
            }
            Heard::Check => {}
        }
    }
}

/// The strip of the rollouts followed now, one line each, with Stop.
pub(in crate::ui) fn follow_strip(theme: &Theme, cx: &App) -> Option<AnyElement> {
    let follows = cx.try_global::<Follows>()?;
    if follows.active.is_empty() {
        return None;
    }
    let text = follows
        .active
        .values()
        .map(|active| active.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let stop = Button::new("write-stop-following")
        .label("Stop")
        .xsmall()
        .on_click(registry::on_click(StopFollowingRollouts));
    Some(
        notice_with("write-following", text.clone(), theme.info, stop)
            .aria_label(text)
            .test_support()
            .into_any_element(),
    )
}

/// What a followed write's line says while its rollout is on its way. The words are the
/// cluster's counts.
pub(in crate::ui) fn rolling_text(done: &str, at: &str) -> String {
    format!("{done} Rolling out: {}…", single_line(at))
}

/// What a followed write's notice says once its rollout ended, and how it is drawn; `None` for a
/// follow that was stopped. Words from the cluster are shown on one line.
pub(in crate::ui) fn followed_text(done: &str, end: &RolloutEnd) -> Option<(String, Tone)> {
    Some(match end {
        RolloutEnd::NoRollout => (done.to_owned(), Tone::Done),
        RolloutEnd::RolledOut => (format!("{done} Rollout finished."), Tone::Done),
        RolloutEnd::Held(why) => (
            format!("{done} Not rolled out: {}.", single_line(why)),
            Tone::Warning,
        ),
        RolloutEnd::Failed(RolloutFailure::Failed(why)) => (
            format!("{done} Rollout failed: {}", single_line(why)),
            Tone::Failed,
        ),
        RolloutEnd::Failed(stuck @ RolloutFailure::TimedOut(_)) => {
            (format!("{done} Rollout stuck: {stuck}."), Tone::Warning)
        }
        RolloutEnd::Failed(RolloutFailure::Superseded) => (
            format!(
                "{done} Stopped following the rollout: the object was changed again before it \
                 finished."
            ),
            Tone::Warning,
        ),
        RolloutEnd::Failed(RolloutFailure::Unread(error)) => {
            let (why, tone) = unread_reason(error);
            (
                format!("{done} Stopped following the rollout: {why}."),
                tone,
            )
        }
        RolloutEnd::Stopped => return None,
        // An end this version does not know: never reported as done.
        _ => (
            format!("{done} Flint can't tell how the rollout ended."),
            Tone::Warning,
        ),
    })
}

/// Why a followed rollout could not be read again, and how that is drawn. The change was made,
/// so this is only why the following stopped: never a request to review or open anything again.
/// A cluster locked, disconnected or connected anew since stops it quietly.
fn unread_reason(error: &WriteError) -> (String, Tone) {
    let stopped = |why: &str| (why.to_owned(), Tone::Stopped);
    let warned = |why: &str| (why.to_owned(), Tone::Warning);
    match error {
        WriteError::Refused(WriteRefusal::Protected { .. }) => stopped("the cluster was locked"),
        WriteError::Refused(WriteRefusal::NotConnected { .. }) => {
            stopped("the cluster was disconnected")
        }
        WriteError::Refused(WriteRefusal::Removed { .. }) => {
            stopped("the context is no longer in your kubeconfig files")
        }
        WriteError::Refused(WriteRefusal::Stopped) => stopped("Flint is stopping"),
        WriteError::ConnectionChanged | WriteError::CredentialChanged | WriteError::Refused(_) => {
            stopped("the cluster's connection changed")
        }
        WriteError::KubeconfigUnreadable => stopped("a kubeconfig file can't be read"),
        WriteError::Gone => warned("the object was deleted"),
        WriteError::Replaced => warned("the object was deleted and created again"),
        WriteError::Failed(why) | WriteError::Rejected(why) => {
            warned(single_line(why).trim_end_matches('.'))
        }
        _ => warned("the object could not be read again"),
    }
}

#[cfg(test)]
mod tests {
    use flint_core::WriteRefusal;
    use flint_core::rollout_follow::{RolloutEnd, RolloutFailure};
    use flint_core::write::WriteError;

    use super::{Tone, followed_text, rolling_text};

    const DONE: &str = "Scaled demo/web on prod from 1 to 3.";

    fn ended(end: RolloutEnd) -> (String, Tone) {
        followed_text(DONE, &end).expect("an end to say")
    }

    // covers #1073: a followed write says where its rollout stands, then whether it finished,
    // failed in the controller's words, got stuck, or was held back; a stopped follow says
    // nothing more.
    #[test]
    fn a_followed_rollout_says_done_stuck_held_or_failed() {
        assert_eq!(
            rolling_text(DONE, "1 of 3 updated, 0 available"),
            format!("{DONE} Rolling out: 1 of 3 updated, 0 available…")
        );
        assert_eq!(
            ended(RolloutEnd::RolledOut),
            (format!("{DONE} Rollout finished."), Tone::Done)
        );
        assert_eq!(ended(RolloutEnd::NoRollout), (DONE.to_owned(), Tone::Done));
        assert_eq!(
            ended(RolloutEnd::Failed(RolloutFailure::Failed(
                "ReplicaSet \"web-1\" has timed out progressing.".to_owned()
            ))),
            (
                format!("{DONE} Rollout failed: ReplicaSet \"web-1\" has timed out progressing."),
                Tone::Failed
            )
        );
        assert_eq!(
            ended(RolloutEnd::Failed(RolloutFailure::TimedOut(
                std::time::Duration::from_secs(600)
            ))),
            (
                format!("{DONE} Rollout stuck: the rollout did not finish within 10 minutes."),
                Tone::Warning
            )
        );
        assert_eq!(
            ended(RolloutEnd::Held(
                "the Deployment is paused: its pods change only once it is resumed".to_owned()
            )),
            (
                format!(
                    "{DONE} Not rolled out: the Deployment is paused: its pods change only once \
                     it is resumed."
                ),
                Tone::Warning
            )
        );
        assert_eq!(
            ended(RolloutEnd::Failed(RolloutFailure::Superseded)).1,
            Tone::Warning
        );
        assert_eq!(followed_text(DONE, &RolloutEnd::Stopped), None);
    }

    // covers #1073: a lock, a disconnect or a new connection stops the following quietly, and no
    // reason asks to review or open anything again: the change was already made.
    #[test]
    fn a_stopped_follow_says_why_without_asking_to_review_again() {
        let cluster = "prod".to_owned();
        let cases = [
            (
                WriteError::Refused(WriteRefusal::Protected {
                    cluster: cluster.clone(),
                }),
                "the cluster was locked",
                Tone::Stopped,
            ),
            (
                WriteError::Refused(WriteRefusal::NotConnected {
                    cluster: cluster.clone(),
                }),
                "the cluster was disconnected",
                Tone::Stopped,
            ),
            (
                WriteError::Refused(WriteRefusal::Moved { cluster }),
                "the cluster's connection changed",
                Tone::Stopped,
            ),
            (
                WriteError::ConnectionChanged,
                "the cluster's connection changed",
                Tone::Stopped,
            ),
            (WriteError::Gone, "the object was deleted", Tone::Warning),
            (
                WriteError::Replaced,
                "the object was deleted and created again",
                Tone::Warning,
            ),
        ];
        for (error, why, tone) in cases {
            let (text, drawn) = ended(RolloutEnd::Failed(RolloutFailure::Unread(error)));
            assert_eq!(
                text,
                format!("{DONE} Stopped following the rollout: {why}.")
            );
            assert_eq!(drawn, tone, "{why}");
            assert!(
                !text.contains("again;") && !text.contains("review"),
                "{text}"
            );
        }
    }
}
