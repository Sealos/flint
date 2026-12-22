//! The words of the events Flint itself writes into a recording: those that say which logs of
//! failed containers are not in it. Written here and read back here, so an export can tell the
//! two apart, count, and give the reason without the technical detail behind it.

use crate::logs::NETWORK_FAILURES;
use crate::redact::hide_server_values;

/// The reason of these events.
pub(super) const EARLIER_LOGS_MISSING: &str = "FailedLogsMissing";

const LOGS_OF: &str = "The logs of ";
const CONTAINER: &str = "container ";
const UNREAD: &str = "'s instance that failed could not be read";
const LEFT_OUT: &str = " more containers' instances that failed are not in this recording: they are \
                        more than one recording reads, or their pods are gone or could not be told \
                        to be this workload's";
/// Said of a pod whose name another one took.
pub(super) const REPLACED: &str = "the pod was replaced";

/// The message for a log that could not be read. `why` is the error as a timeline shows it.
pub(super) fn unread_message(container: &str, why: &str) -> String {
    format!("{LOGS_OF}{CONTAINER}{container}{UNREAD}: {why}")
}

/// The message for `count` logs that were not read at all.
pub(super) fn left_out_message(count: usize) -> String {
    format!("{LOGS_OF}{count}{LEFT_OUT}")
}

/// What one of these messages says, without its technical detail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Missing {
    LeftOut(u64),
    Unread {
        /// `None` when the message is not worded as Flint words it.
        container: Option<String>,
        why: Option<&'static str>,
    },
}

impl Missing {
    pub(super) fn read(message: &str) -> Self {
        let text = message.strip_prefix(LOGS_OF).unwrap_or_default();
        if let Some(count) = text.strip_suffix(LEFT_OUT).and_then(|n| n.parse().ok()) {
            return Missing::LeftOut(count);
        }
        let unread = text
            .strip_prefix(CONTAINER)
            .and_then(|text| text.split_once(UNREAD));
        match unread {
            Some((container, why)) => Missing::Unread {
                container: Some(container.to_owned()),
                why: reason(why),
            },
            None => Missing::Unread {
                container: None,
                why: None,
            },
        }
    }

    /// The message as an export gives it.
    pub(super) fn message(&self) -> String {
        match self {
            Missing::LeftOut(count) => format!("{LOGS_OF}{count}{LEFT_OUT}"),
            Missing::Unread { container, why } => {
                let mut text = match container {
                    Some(container) => format!("{LOGS_OF}{CONTAINER}{container}{UNREAD}"),
                    None => "The logs of an instance that failed could not be read".to_owned(),
                };
                if let Some(why) = why {
                    text.push_str(": ");
                    text.push_str(why);
                }
                text
            }
        }
    }
}

/// The class of an error's text, in words of its own. Quoted names in it are not looked at.
fn reason(why: &str) -> Option<&'static str> {
    let why = hide_server_values(why).to_lowercase();
    let says = |words: &[&str]| words.iter().any(|word| why.contains(word));
    Some(if says(&[REPLACED]) {
        REPLACED
    } else if says(&["timed out", "timeout", "did not answer"]) {
        "timed out"
    } else if says(NETWORK_FAILURES) || says(&["proxy", "not connected", "no connection"]) {
        "no connection"
    } else if says(&[
        "forbidden",
        "unauthorized",
        "denied",
        "http 401",
        "http 403",
    ]) {
        "refused"
    } else if says(&["not found", "notfound", "not available", "http 404"]) {
        "not found"
    } else {
        return None;
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_reads_back_as_what_it_says() {
        assert_eq!(Missing::read(&left_out_message(7)), Missing::LeftOut(7));
        assert_eq!(Missing::LeftOut(7).message(), left_out_message(7));
        let read = Missing::read(&unread_message("app", REPLACED));
        assert_eq!(
            read,
            Missing::Unread {
                container: Some("app".into()),
                why: Some(REPLACED),
            }
        );
        assert_eq!(read.message(), unread_message("app", REPLACED));
    }

    #[test]
    fn an_error_is_named_by_its_class() {
        for (why, class) in [
            ("Forbidden: pods \"p\" is forbidden", Some("refused")),
            ("NotFound: pods \"p\" not found", Some("not found")),
            (
                "the previous instance's logs are not available: gone",
                Some("not found"),
            ),
            (
                "connection refused by the API server; is it running?",
                Some("no connection"),
            ),
            (
                "could not resolve the API server's host name",
                Some("no connection"),
            ),
            ("dial tcp: i/o timeout", Some("timed out")),
            ("something else", None),
            ("failed for \"not found\"", None),
        ] {
            let Missing::Unread { why: found, .. } = Missing::read(&unread_message("app", why))
            else {
                panic!("{why}");
            };
            assert_eq!(found, class, "{why}");
        }
    }

    #[test]
    fn a_message_worded_otherwise_is_not_quoted() {
        let read = Missing::read("detail that is not Flint's");
        assert_eq!(
            read.message(),
            "The logs of an instance that failed could not be read"
        );
    }
}
