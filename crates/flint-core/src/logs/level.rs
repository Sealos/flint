//! The severity of a log line's text: from the level a structured line states (a JSON or logfmt
//! `level`/`severity` field, or klog's leading letter), and from whole words only when a line
//! states none.
//!
//! It runs for every line that arrives, so it allocates nothing and reads each part of a line at
//! most once: a structured lookup either finds the level or gives up in one pass over the line
//! (a line is at most [`super::MAX_LINE_BYTES`]), and the logfmt lookup stops at the first word
//! of prose.

use super::line::Severity;

/// What [`severity_of`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Classification {
    pub severity: Severity,
    /// The line says how severe it is. A line that does not is only [`Severity::Normal`]
    /// because nothing says otherwise, and a view that filters by severity says it hid some.
    pub known: bool,
}

impl Classification {
    fn stated(severity: Severity) -> Self {
        Classification {
            severity,
            known: true,
        }
    }
}

pub(crate) fn severity_of(text: &str) -> Classification {
    let body = text.trim_start();
    let stated = if body.starts_with('{') {
        json_level(body)
    } else {
        klog_level(body).or_else(|| logfmt_level(body))
    };
    stated.map_or_else(|| from_words(text), Classification::stated)
}

/// A level by name, as loggers write them.
fn named_level(name: &str) -> Option<Severity> {
    // slog writes a level between two names as `ERROR+2`.
    let name = name.split_once(['+', '-']).map_or(name, |(name, _)| name);
    let is = |names: &[&str]| names.iter().any(|n| name.eq_ignore_ascii_case(n));
    if is(&[
        "error",
        "err",
        "crit",
        "critical",
        "alert",
        "emerg",
        "emergency",
        "fatal",
        "panic",
        "dpanic",
        "severe",
    ]) {
        Some(Severity::Error)
    } else if is(&["warn", "warning"]) {
        Some(Severity::Warning)
    } else if is(&[
        "trace",
        "debug",
        "info",
        "information",
        "notice",
        "verbose",
        "fine",
        "finer",
        "finest",
    ]) {
        Some(Severity::Normal)
    } else {
        None
    }
}

/// A level by number: syslog's 0 (emergency) to 7 (debug), or the 10 (trace) to 60 (fatal) of
/// pino and bunyan.
fn numbered_level(number: &str) -> Option<Severity> {
    match number.parse::<u32>().ok()? {
        0..=3 => Some(Severity::Error),
        4 => Some(Severity::Warning),
        5..=7 => Some(Severity::Normal),
        10..40 => Some(Severity::Normal),
        40..50 => Some(Severity::Warning),
        50..=60 => Some(Severity::Error),
        _ => None,
    }
}

/// How much a field's name says it is the line's level: a `severity` can also be data the line
/// is about (an alert's), so a `level` wins over it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LevelKey {
    Level,
    Severity,
}

fn level_key(key: &str) -> Option<LevelKey> {
    let is = |names: &[&str]| names.iter().any(|n| key.eq_ignore_ascii_case(n));
    if is(&[
        "level",
        "lvl",
        "loglevel",
        "log.level",
        "log_level",
        "levelname",
        "@level",
    ]) {
        Some(LevelKey::Level)
    } else if is(&["severity"]) {
        Some(LevelKey::Severity)
    } else {
        None
    }
}

/// The index of the quote that closes a string whose text starts at `from`.
fn string_end(bytes: &[u8], mut from: usize) -> Option<usize> {
    while let Some(&b) = bytes.get(from) {
        match b {
            b'"' => return Some(from),
            b'\\' => from += 2,
            _ => from += 1,
        }
    }
    None
}

fn skip_spaces(bytes: &[u8], mut at: usize) -> usize {
    while matches!(bytes.get(at), Some(b' ' | b'\t')) {
        at += 1;
    }
    at
}

/// The level of a line that is a JSON object, from its top-level fields. Read as text rather
/// than parsed, so a line that was cut still states its level.
fn json_level(text: &str) -> Option<Severity> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut severity = None;
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'{' | b'[' => depth += 1,
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    break;
                }
            }
            b'"' => {
                let Some(end) = string_end(bytes, at + 1) else {
                    break;
                };
                let colon = skip_spaces(bytes, end + 1);
                if depth == 1
                    && bytes.get(colon) == Some(&b':')
                    && let Some(key) = level_key(&text[at + 1..end])
                {
                    let value = skip_spaces(bytes, colon + 1);
                    let found = if bytes.get(value) == Some(&b'"') {
                        string_end(bytes, value + 1)
                            .and_then(|end| named_level(&text[value + 1..end]))
                    } else {
                        let digits = bytes[value.min(bytes.len())..]
                            .iter()
                            .take_while(|b| b.is_ascii_digit())
                            .count();
                        numbered_level(&text[value..value + digits])
                    };
                    match key {
                        LevelKey::Level if found.is_some() => return found,
                        LevelKey::Level => {}
                        LevelKey::Severity => severity = severity.or(found),
                    }
                }
                at = end;
            }
            _ => {}
        }
        at += 1;
    }
    severity
}

/// The level of a klog line, `E1218 12:00:00.000000 …`, from its first letter.
fn klog_level(text: &str) -> Option<Severity> {
    let bytes = text.as_bytes().get(..9)?;
    let digits = |range: std::ops::Range<usize>| bytes[range].iter().all(u8::is_ascii_digit);
    if !(digits(1..5) && bytes[5] == b' ' && digits(6..8) && bytes[8] == b':') {
        return None;
    }
    match bytes[0] {
        b'I' => Some(Severity::Normal),
        b'W' => Some(Severity::Warning),
        b'E' | b'F' => Some(Severity::Error),
        _ => None,
    }
}

/// The level of a logfmt line. Only `key=value` pairs and timestamps may stand before the
/// level: `ERROR could not set level=debug` is prose, and its words decide. A number is read
/// only where the line opens with a pair, as `-O level=3` does not.
fn logfmt_level(text: &str) -> Option<Severity> {
    let bytes = text.as_bytes();
    let mut severity = None;
    let mut opens_with_pair = false;
    let mut first = true;
    let mut at = skip_spaces(bytes, 0);
    while at < bytes.len() {
        let key_end = bytes[at..]
            .iter()
            .position(|b| matches!(b, b' ' | b'\t' | b'='))
            .map_or(bytes.len(), |n| at + n);
        let paired = bytes.get(key_end) == Some(&b'=') && key_end > at;
        if first {
            opens_with_pair = paired;
            first = false;
        }
        if !paired {
            if !bytes[at].is_ascii_digit() {
                break;
            }
            at = skip_spaces(bytes, key_end);
            continue;
        }
        let start = key_end + 1;
        let (value, next) = if bytes.get(start) == Some(&b'"') {
            let Some(end) = string_end(bytes, start + 1) else {
                break;
            };
            (&text[start + 1..end], end + 1)
        } else {
            let end = bytes[start..]
                .iter()
                .position(|b| matches!(b, b' ' | b'\t'))
                .map_or(bytes.len(), |n| start + n);
            (&text[start..end], end)
        };
        if let Some(key) = level_key(&text[at..key_end]) {
            let found = named_level(value)
                .or_else(|| opens_with_pair.then(|| numbered_level(value)).flatten());
            match key {
                LevelKey::Level if found.is_some() => return found,
                LevelKey::Level => {}
                LevelKey::Severity => severity = severity.or(found),
            }
        }
        at = skip_spaces(bytes, next);
    }
    severity
}

/// Severity from whole words (runs of letters, digits and `_`), for a line that states no
/// level. Case-insensitive: `fatal`, `panic`, and any word ending in `Exception` or `Error` mark
/// an error, `warn` and `warning` a warning. An error wins over a warning. A field that says
/// there is no error (`"error":null`, `hasError=false`) and "no error found" do not count.
/// An uppercase `INFO`, `DEBUG`, `TRACE` or `NOTICE` states an ordinary line.
fn from_words(text: &str) -> Classification {
    let word_char = |c: char| c.is_alphanumeric() || c == '_';
    let mut severity = Severity::Normal;
    let mut known = false;
    let mut previous = "";
    let mut rest = text;
    while let Some(start) = rest.find(word_char) {
        let tail = &rest[start..];
        let end = tail.find(|c| !word_char(c)).unwrap_or(tail.len());
        let (word, after) = tail.split_at(end);
        if is_error_word(word) {
            if !says_none(after) && !denied(previous, word, after) {
                return Classification::stated(Severity::Error);
            }
        } else if word.eq_ignore_ascii_case("warn") || word.eq_ignore_ascii_case("warning") {
            severity = Severity::Warning;
            known = true;
        } else if matches!(word, "INFO" | "DEBUG" | "TRACE" | "NOTICE") {
            known = true;
        }
        previous = word;
        rest = after;
    }
    Classification { severity, known }
}

fn is_error_word(word: &str) -> bool {
    ["fatal", "panic"]
        .iter()
        .any(|w| word.eq_ignore_ascii_case(w))
        || ends_with_ignore_ascii_case(word, "error")
        || ends_with_ignore_ascii_case(word, "exception")
}

fn ends_with_ignore_ascii_case(word: &str, suffix: &str) -> bool {
    let (w, s) = (word.as_bytes(), suffix.as_bytes());
    w.len() >= s.len() && w[w.len() - s.len()..].eq_ignore_ascii_case(s)
}

/// Whether what follows an error word gives it an empty, null, false or zero value, and nothing
/// more: `error: none of the replicas answered` is still an error.
fn says_none(after: &str) -> bool {
    let after = after.strip_prefix('"').unwrap_or(after).trim_start();
    let (pair, value) = match after.as_bytes().first() {
        Some(b'=') => (true, &after[1..]),
        Some(b':') => (false, &after[1..]),
        _ => return false,
    };
    // `error=` with nothing after it is an empty value; `error:` may go on to the next line.
    if pair && (value.is_empty() || value.starts_with(' ')) {
        return true;
    }
    let value = value.trim_start();
    if value.starts_with("\"\"") || value.starts_with("''") {
        return true;
    }
    let value = value.strip_prefix(['"', '\'']).unwrap_or(value);
    ["null", "nil", "<nil>", "none", "false", "0"]
        .iter()
        .any(|empty| {
            value
                .get(..empty.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(empty))
                && match value[empty.len()..].chars().next() {
                    None | Some(',' | '}' | ']' | ')' | ';' | '"' | '\'') => true,
                    Some(c) => pair && c.is_whitespace(),
                }
        })
}

/// "No error found", "no errors" at the end of a line.
fn denied(previous: &str, word: &str, after: &str) -> bool {
    if !(previous.eq_ignore_ascii_case("no") && word.eq_ignore_ascii_case("error")) {
        return false;
    }
    let after = after.trim_start_matches([' ', '.']);
    after.is_empty()
        || ["found", "detected", "occurred", "reported"]
            .iter()
            .any(|verb| after.starts_with(verb))
}

#[cfg(test)]
mod tests {
    use super::*;
    use Severity::{Error, Normal, Warning};

    #[track_caller]
    fn check(cases: &[(&str, Severity, bool)]) {
        for &(text, severity, known) in cases {
            assert_eq!(
                severity_of(text),
                Classification { severity, known },
                "{text:?}"
            );
        }
    }

    // covers UP-43
    #[test]
    fn a_json_level_decides() {
        check(&[
            (r#"{"level":"err","msg":"x"}"#, Error, true),
            (r#"{"level":"crit","msg":"x"}"#, Error, true),
            (r#"{"level":"ALERT"}"#, Error, true),
            (r#"{"level":"emerg"}"#, Error, true),
            (r#"{"severity":"CRITICAL"}"#, Error, true),
            (r#"{"level":50,"msg":"x"}"#, Error, true),
            (r#"{"level":3}"#, Error, true),
            (r#"{"level":40}"#, Warning, true),
            (r#"{"level":30}"#, Normal, true),
            (r#"{"msg":"x","lvl": "warn"}"#, Warning, true),
            (r#"{"level":"info","error":null}"#, Normal, true),
            (
                r#"{"level":"info","hasError":false,"msg":"panic"}"#,
                Normal,
                true,
            ),
            (r#"{"severity":"critical","level":"info"}"#, Normal, true),
            // Cut off mid-line: the level before the cut still counts.
            (r#"{"level":"error","msg":"a very lo"#, Error, true),
            // A nested or quoted level is not the line's.
            (r#"{"alert":{"level":"error"},"msg":"ok"}"#, Normal, false),
            (r#"{"msg":"set \"level\":\"error\""}"#, Normal, false),
            // A level nothing recognizes leaves the words to decide.
            (r#"{"level":"loud","msg":"boom error"}"#, Error, true),
            (r#"{"level":"loud","msg":"boom"}"#, Normal, false),
            (r#"{"level":null,"error":null}"#, Normal, false),
        ]);
    }

    // covers UP-43
    #[test]
    fn a_klog_letter_decides() {
        check(&[
            (
                "E1218 12:00:00.000000       1 x.go:1] sync failed",
                Error,
                true,
            ),
            ("F1218 12:00:00.000000       1 x.go:1] gone", Error, true),
            ("W1218 12:00:00.000000       1 x.go:1] slow", Warning, true),
            (
                "I1218 12:00:00.000000       1 x.go:1] no error here",
                Normal,
                true,
            ),
            ("E1218 is the code", Normal, false),
        ]);
    }

    // covers UP-43
    #[test]
    fn a_logfmt_level_decides() {
        check(&[
            ("level=error msg=x", Error, true),
            (
                r#"time="2024-01-01T00:00:00Z" level=warning msg="x""#,
                Warning,
                true,
            ),
            ("ts=1 severity=crit", Error, true),
            ("2024/01/01 12:00:00 level=error msg=x", Error, true),
            (r#"level=info msg="no error" error=nil"#, Normal, true),
            (r#"level=info msg="panic averted""#, Normal, true),
            ("level=ERROR+2 msg=x", Error, true),
            ("level=50 msg=x", Error, true),
            // Prose that mentions a level: its words decide.
            ("ERROR could not set level=debug", Error, true),
            ("built with -O level=3", Normal, false),
            (r#"msg="use level=error" ok=1"#, Normal, false),
        ]);
    }

    // covers UP-43
    #[test]
    fn words_decide_only_without_a_level() {
        check(&[
            ("ERROR something broke", Error, true),
            ("FATAL: out of memory", Error, true),
            ("thread 'main' panicked", Normal, false),
            ("panic: runtime error", Error, true),
            ("java.lang.NullPointerException: x", Error, true),
            ("raise ValueError('bad')", Error, true),
            ("WARN disk almost full", Warning, true),
            ("[warning] slow", Warning, true),
            ("WARN then ERROR", Error, true),
            ("2024 INFO started", Normal, true),
            ("warnings: 3", Normal, false),
            ("errors: 0", Normal, false),
            ("ERROR_CODE=0", Normal, false),
            ("errorCount=0", Normal, false),
            (r#"done "error":null"#, Normal, false),
            ("done hasError=false", Normal, false),
            ("done error= retries=1", Normal, false),
            (r#"done err_error="" x"#, Normal, false),
            ("done lastError: nil", Normal, false),
            ("no error found", Normal, false),
            ("finished, no error", Normal, false),
            ("error: none of the replicas answered", Error, true),
            ("error=timeout", Error, true),
            ("Error:", Error, true),
            ("error: 0x1f", Error, true),
            ("there is no error handler", Error, true),
            ("all good", Normal, false),
            ("", Normal, false),
        ]);
    }

    /// The longest lines a buffer keeps, in the shapes that make each lookup read furthest.
    fn long_lines() -> [String; 4] {
        let fill = |unit: &str| unit.repeat(super::super::MAX_LINE_BYTES / unit.len());
        [
            format!(r#"{{"a":[{}],"level":"error"}}"#, fill(r#"{"b":"c\"d"},"#)),
            format!("{} level=error", fill("k=v ")),
            format!("{} error", fill("error=nil ")),
            fill("{\"\\"),
        ]
    }

    // covers UP-43
    #[test]
    fn the_longest_lines_are_read_to_the_end() {
        let [json, logfmt, words, broken] = long_lines();
        check(&[
            (&json, Error, true),
            (&logfmt, Error, true),
            (&words, Error, true),
            (&broken, Normal, false),
        ]);
    }

    /// A measurement, not a test: `cargo test --release -p flint-core classifying_cost --
    /// --ignored --nocapture`.
    #[test]
    #[ignore = "a measurement"]
    fn classifying_cost() {
        let short = [
            r#"{"level":"info","ts":1.7,"msg":"request done","status":200}"#.to_owned(),
            "I1218 12:00:00.000000       1 x.go:1] synced".to_owned(),
            "10.0.0.1 - - GET /healthz 200 12 bytes".to_owned(),
        ];
        for text in short.iter().chain(&long_lines()) {
            let rounds = 20_000_000 / text.len().max(100);
            let start = std::time::Instant::now();
            for _ in 0..rounds {
                std::hint::black_box(severity_of(std::hint::black_box(text)));
            }
            println!(
                "{:>6} bytes: {:?} a line",
                text.len(),
                start.elapsed() / rounds as u32
            );
        }
    }
}
