//! How far into a failure reason Helm stored it is shown: the reason ends at a credential key
//! whose value is on the next line, and at a PEM block that does not end. Where such a value
//! stops is not guessed at, so everything after is left out.

// module-tests: ../helm_tests.rs

use std::sync::LazyLock;

use regex::Regex;

use crate::redact::patterns::{pem_begin, pem_end};
use crate::redact::{FLAG_KEYS, KEYS};

/// A line that names a credential, by the redactor's own key words or a header that carries one,
/// and leaves its value to the lines below: nothing after the separator but YAML tags, anchors
/// and block indicators, an opening bracket, a quote that does not close, or a comment; or a
/// backslash that continues the line. `key` is what is still shown of the line.
static VALUE_BELOW: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        concat!(
            r#"(?i)(?:^|[^A-Za-z0-9_.\-])(?:"#,
            r#"(?P<key>(?:{keys}|authorization|cookie|auth)\\*["']?[ \t]*(?:=>|:=|[:=]|%3d))"#,
            r#"(?:.*\\|[ \t]*(?:[!&][^ \t]*[ \t]*)*"#,
            r#"(?:[|>][+\-0-9]*|[\[{{(]|\\*"[^"]*|\\*'[^']*)?[ \t]*(?:#.*)?)"#,
            r#"|(?P<flag>--?(?:{flags}))[ \t]*\\?"#,
            r#")$"#,
        ),
        keys = KEYS,
        flags = FLAG_KEYS,
    ))
    .expect("the reason's key rule builds")
});

/// The bytes of `reason` that may be shown, once redacted.
pub(super) fn shown_end(reason: &str) -> usize {
    let mut start = 0;
    let mut end = reason.len();
    for line in reason.split_inclusive('\n') {
        let found = VALUE_BELOW.captures(line.trim_end());
        if let Some(key) = found.and_then(|c| c.name("key").or_else(|| c.name("flag"))) {
            end = start + key.end();
            break;
        }
        start += line.len();
    }
    end.min(open_block_end(reason).unwrap_or(reason.len()))
}

/// Where the opening line of the first PEM block that does not end stops.
fn open_block_end(text: &str) -> Option<usize> {
    let mut from = 0;
    while let Some((span, label)) = pem_begin(&text[from..]) {
        let after = from + span.end;
        match pem_end(&text[after..], label) {
            Some(end) => from = after + end,
            None => return Some(after),
        }
    }
    None
}
