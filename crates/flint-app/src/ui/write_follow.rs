//! Following a confirmed write's rollout in the strips over the dock (#1073).
//!
//! After a scale, a restart or an applied edit of a workload, the confirmation
//! ([`super::write_confirm`]) hands its write here: while the rollout is followed it is a line of
//! the following strip of the window it was confirmed in, which says where it stands and offers
//! Stop following for that line alone, and Stop all for that window's lines once there are
//! several; once it ends, the write's done notice says how, or a notice that stays until it is
//! dismissed if it did not end well ([`super::write_notices`]). Following only reads
//! ([`flint_core::rollout_follow`]): stopping it, closing its window or writing the same object
//! again sends nothing to the cluster. A fleet action's wait for each cluster's rollout is its
//! own ([`super::fleet_view`]) and is not stopped from here.
//!
//! Active follows are kept apart from the done notice, so a newer write's progress is never
//! hidden by an older one's end. A newer write of the same object ends the older follow, which
//! then says nothing: its rollout is the newer write's now.

use std::collections::BTreeMap;

use flint_core::display::single_line;
use flint_core::rollout_follow::{RolloutEnd, RolloutFailure, RolloutFollow};
use flint_core::write::{WriteError, WriteOutcome};
use flint_core::{KindId, WriteRefusal};
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::Button;
use gpui_kit::component::{Sizable as _, Theme};
use gpui_kit::*;

use super::notice::{notice_stack, stacked_notice_with};
use super::registry::{self, StopFollowingRollout, StopFollowingRollouts};
use super::write_confirm::{DONE_SHOWN, Tone, show};
use super::write_notices::{self, Written};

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
    written: Written,
    /// What the write did, which names its object.
    done: String,
    /// The object's kind, which `done` leaves out: a Deployment and a StatefulSet of one name
    /// are followed apart.
    kind: String,
    text: String,
    /// The window whose strip shows it, and whose Stop all ends it; `None` (a confirmation
    /// without a window) is shown in none and stopped only as every follow is.
    window: Option<WindowId>,
    /// A newer write of the object is on its way: how this rollout ended meanwhile is said only
    /// if that write does not go through, as it may be what ended it.
    rewriting: bool,
    ended: Option<RolloutEnd>,
}

impl Active {
    fn shown_in(&self, window: WindowId) -> bool {
        self.window == Some(window)
    }
}

impl Follows {
    /// Adds a line for a write to `written`, shown in `window`, and says which it is.
    fn add(&mut self, written: Written, done: String, window: Option<WindowId>) -> u64 {
        self.next += 1;
        let text = format!("{done} {FOLLOWING}");
        let active = Active {
            kind: kind_word(written.key.kind()),
            written,
            done,
            text,
            window,
            rewriting: false,
            ended: None,
        };
        self.active.insert(self.next, active);
        self.next
    }

    /// The lines `window`'s strip shows, oldest first.
    fn shown_in(&self, window: WindowId) -> impl Iterator<Item = (u64, &Active)> {
        self.active
            .iter()
            .filter(move |(_, active)| active.shown_in(window))
            .map(|(id, active)| (*id, active))
    }

    /// Ends the follows `gone` picks, saying whether any was there.
    fn remove_where(&mut self, gone: impl Fn(u64, &Active) -> bool) -> bool {
        let before = self.active.len();
        self.active.retain(|id, active| !gone(*id, active));
        self.active.len() != before
    }
}

/// A follow started for a write: which line is its, and what the write did.
pub(in crate::ui) struct Followed {
    id: u64,
    done: String,
}

/// Starts the line of a write to `written` that did `done`, whose rollout is followed from now on,
/// on the strip of `window` (the one the write was confirmed in).
pub(in crate::ui) fn start(
    written: Written,
    done: String,
    window: Option<WindowId>,
    cx: &mut App,
) -> Followed {
    let id = cx.update_default_global::<Follows, _>(|follows, _| {
        follows.add(written, done.clone(), window)
    });
    cx.refresh_windows();
    Followed { id, done }
}

/// Ends every follow of `written`, saying nothing: a newer write of it went through.
pub(in crate::ui) fn stop_object(written: &Written, cx: &mut App) {
    remove_where(|_, active| active.written == *written, cx);
}

/// A newer write of `written` is on its way: its follows go on, but say no end until
/// [`stop_object`] or [`not_written`].
pub(in crate::ui) fn rewriting(written: &Written, cx: &mut App) {
    cx.update_default_global::<Follows, _>(|follows, _| {
        for active in follows.active.values_mut() {
            active.rewriting |= active.written == *written;
        }
    });
}

/// The newer write of `written` did not go through: its follows say how they ended meanwhile, if
/// they did, and go on otherwise.
pub(in crate::ui) fn not_written(written: &Written, cx: &mut App) {
    let ended: Vec<(u64, RolloutEnd)> = cx.update_default_global::<Follows, _>(|follows, _| {
        follows
            .active
            .iter_mut()
            .filter(|(_, active)| active.written == *written)
            .filter_map(|(id, active)| {
                active.rewriting = false;
                Some((*id, active.ended.take()?))
            })
            .collect()
    });
    for (id, end) in ended {
        say_ended(id, &end, cx);
    }
}

/// Ends the follow on line `id` alone, if `window`'s strip shows it, saying nothing (its row's
/// Stop following). Its reads stop at their next check; every other follow goes on.
pub(in crate::ui) fn stop_one(id: u64, window: WindowId, cx: &mut App) {
    remove_where(|line, active| line == id && active.shown_in(window), cx);
}

/// Ends every follow `window`'s strip shows, saying nothing (Stop all). Follows shown in other
/// windows go on.
pub(in crate::ui) fn stop_in(window: WindowId, cx: &mut App) {
    remove_where(|_, active| active.shown_in(window), cx);
}

/// Whether any rollout is followed now, in any window.
pub(in crate::ui) fn is_following(cx: &App) -> bool {
    cx.try_global::<Follows>()
        .is_some_and(|follows| !follows.active.is_empty())
}

/// Whether `window`'s strip shows a followed rollout.
pub(in crate::ui) fn is_following_in(window: WindowId, cx: &App) -> bool {
    cx.try_global::<Follows>()
        .is_some_and(|follows| follows.shown_in(window).next().is_some())
}

fn remove_where(gone: impl Fn(u64, &Active) -> bool, cx: &mut App) {
    let removed = cx.update_default_global::<Follows, _>(|follows, _| follows.remove_where(gone));
    if removed {
        cx.refresh_windows();
    }
}

fn is_active(id: u64, cx: &App) -> bool {
    cx.try_global::<Follows>()
        .is_some_and(|follows| follows.active.contains_key(&id))
}

/// Takes `id`'s line down, and gives it if it was still there.
fn take(id: u64, cx: &mut App) -> Option<Active> {
    let taken = cx.update_default_global::<Follows, _>(|follows, _| follows.active.remove(&id));
    if taken.is_some() {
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

/// Takes `followed`'s line down and, if it was still followed, says how its rollout ended: in
/// the done notice, or in one that stays if it did not end well. While the object is written
/// again, that waits for how the write goes.
pub(in crate::ui) fn say_followed(followed: &Followed, end: &RolloutEnd, cx: &mut App) {
    let waits = cx.update_default_global::<Follows, _>(|follows, _| {
        let active = follows.active.get_mut(&followed.id);
        active.filter(|active| active.rewriting).map(|active| {
            active.ended = Some(end.clone());
        })
    });
    if waits.is_none() {
        say_ended(followed.id, end, cx);
    }
}

/// Takes line `id` down and says how its rollout ended, if it was still followed.
fn say_ended(id: u64, end: &RolloutEnd, cx: &mut App) {
    let Some(active) = take(id, cx) else {
        return;
    };
    if let Some((text, tone)) = followed_text(&active.done, end) {
        match tone {
            Tone::Done | Tone::Stopped => {
                show(text, tone, Some(DONE_SHOWN), cx);
            }
            Tone::Warning | Tone::Failed => write_notices::keep(&active.written, text, tone, cx),
        }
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
/// stop with it, and nothing more is said. Only an end already heard while a newer write was on
/// its way is still told if that write does not go through ([`not_written`]), in the windows left.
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

/// The kind of a followed object as a row names it: the workload kinds whose rollouts are
/// followed by their names, any other by its resource and group: a custom resource can have the
/// plural of a built-in one.
pub(in crate::ui) fn kind_word(kind: &KindId) -> String {
    match kind.as_str() {
        "deployments.apps" => "Deployment".to_owned(),
        "statefulsets.apps" => "StatefulSet".to_owned(),
        "daemonsets.apps" => "DaemonSet".to_owned(),
        "jobs.batch" => "Job".to_owned(),
        "cronjobs.batch" => "CronJob".to_owned(),
        other => other.to_owned(),
    }
}

/// What a followed rollout's row says: its object's kind, then where it stands.
fn row_text(active: &Active) -> String {
    format!("{}: {}", active.kind, active.text)
}

/// The accessible name of a row's Stop following, which says whose rollout it stops.
fn stop_label(active: &Active) -> String {
    format!(
        "Stop following the {} rollout: {}",
        active.kind, active.done
    )
}

/// What the Stop all control of a strip with `count` lines says; `None` with one line, whose own
/// Stop following is enough.
fn stop_all_label(count: usize) -> Option<String> {
    (count > 1).then(|| format!("Stop all ({count})"))
}

/// `window`'s stack of the writes that did not end well and, under them, the rollouts followed
/// now, each with its own controls, and Stop all over the rollouts once there are several. It
/// scrolls past its share of the pane, and is `focus`'s scope, so Tab reaches its controls.
pub(in crate::ui) fn follow_strips(
    window: WindowId,
    focus: &FocusHandle,
    theme: &Theme,
    cx: &App,
) -> Vec<AnyElement> {
    let mut rows = write_notices::rows(theme, cx);
    let following: Vec<AnyElement> = cx
        .try_global::<Follows>()
        .into_iter()
        .flat_map(|follows| follows.shown_in(window))
        .map(|(id, active)| {
            let text = row_text(active);
            let stop = Button::new(("write-stop-following", id))
                .label("Stop Following")
                .accessibility_label(stop_label(active))
                .xsmall()
                .on_click(registry::on_click(StopFollowingRollout { id }));
            stacked_notice_with(("write-following", id), text.clone(), theme.info, stop)
                .aria_label(text)
                .test_support()
                .into_any_element()
        })
        .collect();
    if let Some(label) = stop_all_label(following.len()) {
        let text = format!("Following {} rollouts.", following.len());
        let stop = Button::new("write-stop-following-all")
            .label(label)
            .xsmall()
            .on_click(registry::on_click(StopFollowingRollouts));
        rows.push(
            stacked_notice_with("write-following-all", text.clone(), theme.info, stop)
                .aria_label(text)
                .test_support()
                .into_any_element(),
        );
    }
    rows.extend(following);
    if rows.is_empty() {
        return Vec::new();
    }
    let stack = notice_stack("write-following", rows).track_focus(focus);
    vec![stack.into_any_element()]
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
    use flint_core::KindId;
    use flint_core::WriteRefusal;
    use flint_core::rollout_follow::{RolloutEnd, RolloutFailure};
    use flint_core::write::WriteError;
    use gpui_kit::{TestAppContext, WindowId};

    use super::{
        Follows, Tone, followed_text, is_active, is_following, is_following_in, kind_word,
        not_written, rewriting, rolling_text, row_text, say_followed, start, stop_all_label,
        stop_in, stop_label, stop_object, stop_one,
    };
    use crate::ui::resource_actions::WriteKey;
    use crate::ui::write_notices::{self, Written};

    fn key(name: &str) -> WriteKey {
        WriteKey::new(
            "prod",
            &KindId::new("apps", "deployments"),
            Some("demo"),
            name,
        )
    }

    fn written(name: &str) -> Written {
        Written {
            key: key(name),
            server: None,
        }
    }

    fn shown(follows: &Follows, window: WindowId) -> Vec<String> {
        follows
            .shown_in(window)
            .map(|(_, active)| active.done.clone())
            .collect()
    }

    // covers #1330: stopping one followed rollout keeps every other one followed, and a window's
    // strip shows only the rollouts confirmed in it.
    #[test]
    fn dismissing_one_follow_keeps_the_others() {
        let (here, there) = (WindowId::from(1), WindowId::from(2));
        let mut follows = Follows::default();
        let web = follows.add(written("web"), "web".to_owned(), Some(here));
        follows.add(written("api"), "api".to_owned(), Some(here));
        follows.add(written("db"), "db".to_owned(), Some(there));
        assert_eq!(shown(&follows, here), ["web", "api"]);
        assert_eq!(shown(&follows, there), ["db"]);

        assert!(follows.remove_where(|id, _| id == web));
        assert_eq!(shown(&follows, here), ["api"]);
        assert_eq!(shown(&follows, there), ["db"]);
        assert!(!follows.remove_where(|id, _| id == web), "already gone");
    }

    // covers #1330: a Deployment and a StatefulSet of one name, both restarted, have rows and
    // Stop following controls that say which is which.
    #[test]
    fn rows_name_the_kind_they_follow() {
        let here = WindowId::from(1);
        let done = "Restarted demo/web on prod.";
        let mut follows = Follows::default();
        let kinds = [
            ("deployments", "Deployment"),
            ("statefulsets", "StatefulSet"),
        ];
        for (plural, _) in kinds {
            let key = WriteKey::new("prod", &KindId::new("apps", plural), Some("demo"), "web");
            let written = Written { key, server: None };
            follows.add(written, done.to_owned(), Some(here));
        }
        let rows: Vec<_> = follows.shown_in(here).map(|(_, a)| row_text(a)).collect();
        let labels: Vec<_> = follows.shown_in(here).map(|(_, a)| stop_label(a)).collect();
        for (ix, (_, word)) in kinds.iter().enumerate() {
            assert_eq!(rows[ix], format!("{word}: {done} Following the rollout…"));
            assert_eq!(
                labels[ix],
                format!("Stop following the {word} rollout: {done}")
            );
        }
        assert_ne!(rows[0], rows[1]);
        // A custom resource of the same plural is not called the built-in one.
        assert_eq!(
            kind_word(&KindId::new("example.dev", "deployments")),
            "deployments.example.dev"
        );
    }

    // covers #1330: Stop all appears only with more than one rollout, and counts them.
    #[test]
    fn stop_all_is_offered_only_for_several_follows() {
        assert_eq!(stop_all_label(0), None);
        assert_eq!(stop_all_label(1), None);
        assert_eq!(stop_all_label(3).as_deref(), Some("Stop all (3)"));
    }

    // covers #1330: a row's Stop following ends that follow alone, Stop all ends this window's
    // follows only, and a newer write of an object still ends that object's follow.
    #[gpui_kit::test]
    fn stop_ends_only_its_own_follows(cx: &mut TestAppContext) {
        let (here, there) = (WindowId::from(1), WindowId::from(2));
        cx.update(|cx| {
            let web = start(written("web"), "Scaled web.".to_owned(), Some(here), cx);
            let api = start(written("api"), "Scaled api.".to_owned(), Some(here), cx);
            let db = start(written("db"), "Scaled db.".to_owned(), Some(there), cx);
            let windowless = start(written("cache"), "Scaled cache.".to_owned(), None, cx);
            assert!(is_following_in(here, cx) && is_following_in(there, cx));

            stop_one(db.id, here, cx);
            assert!(
                is_active(db.id, cx),
                "another window's line is not stopped from here"
            );
            stop_one(web.id, here, cx);
            assert!(!is_active(web.id, cx));
            assert!(is_active(api.id, cx) && is_active(db.id, cx));

            stop_in(here, cx);
            assert!(!is_active(api.id, cx), "this window's follow ends");
            assert!(is_active(db.id, cx), "the other window's follow goes on");
            assert!(
                is_active(windowless.id, cx),
                "a follow of no window is not this one's"
            );
            assert!(!is_following_in(here, cx));
            assert!(is_following_in(there, cx) && is_following(cx));

            // The same name on a context pointed at another server is another object.
            let elsewhere = Written {
                server: Some("https://other.example.invalid".to_owned()),
                ..written("db")
            };
            stop_object(&elsewhere, cx);
            assert!(is_active(db.id, cx));
            stop_object(&written("db"), cx);
            stop_object(&written("cache"), cx);
            assert!(!is_following(cx));
        });
    }

    // covers #1416: while its object is written again a rollout says no end, which the write may
    // have caused; one that goes through drops it, and one that is refused lets it be told.
    #[gpui_kit::test]
    fn an_end_during_a_newer_write_waits_for_it(cx: &mut TestAppContext) {
        let failed = RolloutEnd::Failed(RolloutFailure::Failed("it gave up.".to_owned()));
        cx.update(|cx| {
            for (goes_through, told) in [(true, 0), (false, 1)] {
                let web = start(written("web"), "Scaled web.".to_owned(), None, cx);
                rewriting(&written("web"), cx);
                say_followed(&web, &failed, cx);
                assert!(!write_notices::any(cx) && is_active(web.id, cx));
                if goes_through {
                    stop_object(&written("web"), cx);
                } else {
                    not_written(&written("web"), cx);
                }
                assert_eq!(write_notices::kept(cx).len(), told);
                assert!(!is_active(web.id, cx));
            }
            // One that had not ended goes on, and says its end as before.
            let api = start(written("api"), "Scaled api.".to_owned(), None, cx);
            rewriting(&written("api"), cx);
            not_written(&written("api"), cx);
            assert!(is_active(api.id, cx));
            say_followed(&api, &failed, cx);
            assert_eq!(write_notices::kept(cx).len(), 2);
        });
    }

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
