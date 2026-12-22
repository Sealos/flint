//! What Copy Error puts on the clipboard for a failed shell or log tab: the error under a line that
//! says what failed, where and when, so it still says so in an incident channel.

use jiff::Timestamp;

/// `error` under one line naming `what` (with its cluster) and when it failed, in UTC, which reads
/// the same to everyone it is sent to. `error` comes with its credentials hidden already; the names
/// in `what` go through the same rules here.
pub(super) fn copied_error(what: &str, at: Timestamp, error: &str) -> String {
    let what = flint_core::redact::hide_server_credentials(what);
    format!("{what}, {}\n{error}", at.strftime("%Y-%m-%d %H:%M:%S UTC"))
}

#[cfg(test)]
mod tests {
    use super::*;

    // covers UP-40, UP-41: a pasted error says what failed, where and when, in one line of its own.
    #[test]
    fn a_copied_error_leads_with_where_and_when() {
        let at: Timestamp = "2026-12-22T14:03:05.25Z".parse().unwrap();
        assert_eq!(
            copied_error("Shell in pod web-1 on prod", at, "reset"),
            "Shell in pod web-1 on prod, 2026-12-22 14:03:05 UTC\nreset"
        );
        let named = "Logs of pod web-1 on https://u:hunter2pass@10.0.0.1:6443";
        let copied = copied_error(named, at, "reset");
        assert!(copied.starts_with("Logs of pod web-1 on "), "{copied}");
        assert!(!copied.contains("hunter2pass"), "{copied}");
    }
}
