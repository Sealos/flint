//! The severity of a log line's text: from the level a structured line states (a JSON or logfmt
//! `level`/`severity` field, or klog's leading letter), and from whole words only when a line
//! states none.
//!
//! It runs for every line that arrives, so it allocates nothing and passes over a line a few
//! times at most (a line is at most [`super::MAX_LINE_BYTES`]); the logfmt lookup stops at the
//! first word of prose.
//!
//! In doubt a line is an error, or states no level and is counted by a filter that leaves it
//! out: it is never quietly taken for harmless.

use super::line::Severity;

/// What [`severity_of`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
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
    if is_json(body) {
        return json_severity(body);
    }
    if let Some(severity) = klog_level(body) {
        return Classification::stated(severity);
    }
    let stated = logfmt_level(body);
    match stated.severity() {
        Some(severity) => Classification::stated(severity),
        None => stated.judge(from_words(text)),
    }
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

fn is_one_of(word: &str, names: &[&str]) -> bool {
    names.iter().any(|n| word.eq_ignore_ascii_case(n))
}

/// Whether a field states the line's level. A line may have several, by name and by number:
/// the most severe one counts.
fn is_level_key(key: &str) -> bool {
    is_one_of(
        key,
        &[
            "level",
            "lvl",
            "loglevel",
            "log.level",
            "log_level",
            "levelname",
            "@level",
            "severity",
        ],
    )
}

/// Whether a JSON line's field holds its message.
fn is_message_key(key: &str) -> bool {
    is_one_of(
        key,
        &[
            "msg",
            "message",
            "log",
            "event",
            "short_message",
            "@m",
            "@message",
        ],
    )
}

/// Whether a JSON line's field reports an error when it is not empty.
fn is_error_key(key: &str) -> bool {
    key.eq_ignore_ascii_case("err")
        || ["error", "errors", "exception"]
            .iter()
            .any(|suffix| ends_with_ignore_ascii_case(key, suffix))
}

/// A level name without the colour codes a logger wrapped it in, as JSON escapes them
/// (`\u001b[31mERROR\u001b[0m`). Raw ones were stripped from the line already.
fn plain_name(mut name: &str) -> &str {
    while let Some(code) = name
        .strip_prefix("\\u001b[")
        .or_else(|| name.strip_prefix("\\u001B["))
    {
        name = code.split_once('m').map_or("", |(_, rest)| rest);
    }
    name.split_once("\\u001").map_or(name, |(name, _)| name)
}

/// The levels a structured line states, gathered field by field.
#[derive(Default)]
struct Stated {
    named: Option<Severity>,
    number: Option<Severity>,
    /// A number from 0 to 3, which syslog reads as an error.
    low: Option<Severity>,
    /// The line has a verbosity field `v`, so a low number counts verbosity, not severity.
    verbosity: bool,
    /// The line has a level field, understood or not.
    field: bool,
}

impl Stated {
    /// Reads a level field's value: a name, or a number written either way.
    fn read(&mut self, value: &str) {
        self.field = true;
        let value = plain_name(value);
        if let Some(level) = named_level(value) {
            self.named = self.named.max(Some(level));
        } else if value.parse::<u32>().is_ok_and(|n| n <= 3) {
            self.low = self.low.max(numbered_level(value));
        } else {
            self.number = self.number.max(numbered_level(value));
        }
    }

    /// The most severe level stated.
    fn severity(&self) -> Option<Severity> {
        let low = self.low.filter(|_| !self.verbosity);
        self.named.max(self.number).max(low)
    }

    /// What the words say of a line whose level fields state nothing Flint understands: they
    /// can find it severe, but not harmless.
    fn judge(&self, mut words: Classification) -> Classification {
        words.known &= !self.field || words.severity != Severity::Normal;
        words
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

/// Whether `text` opens as a JSON object does, rather than as `{main} started`.
fn is_json(text: &str) -> bool {
    text.strip_prefix('{')
        .is_some_and(|rest| rest.trim_start().starts_with(['"', '}']))
}

/// Calls `field` with each top-level key of the object `text` opens with, and the text its
/// value starts. Read as text rather than parsed, so a line that was cut still has its fields.
/// Returns what follows the object.
fn json_fields<'a>(text: &'a str, mut field: impl FnMut(&'a str, &'a str)) -> &'a str {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'{' | b'[' => depth += 1,
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return &text[at + 1..];
                }
            }
            b'"' => {
                let Some(end) = string_end(bytes, at + 1) else {
                    break;
                };
                let colon = skip_spaces(bytes, end + 1);
                if depth == 1 && bytes.get(colon) == Some(&b':') {
                    let value = skip_spaces(bytes, colon + 1).min(bytes.len());
                    field(&text[at + 1..end], &text[value..]);
                }
                at = end;
            }
            _ => {}
        }
        at += 1;
    }
    ""
}

/// The text of the string `value` opens, up to where a cut line ends.
fn string_value(value: &str) -> Option<&str> {
    let inner = value.strip_prefix('"')?;
    Some(string_end(inner.as_bytes(), 0).map_or(inner, |end| &inner[..end]))
}

/// Values that say there is nothing to report.
const NOTHING: [&str; 7] = ["", "null", "nil", "<nil>", "none", "false", "0"];

/// How much of a value is read to tell whether it is empty, with what follows it. A line can
/// name an error field thousands of times, so reading each to its end would be quadratic.
const HEAD: usize = 64;

#[cfg(test)]
thread_local! {
    /// Bytes of values read to tell whether they are empty, for the test that bounds the work.
    static EXAMINED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The first [`HEAD`] bytes of `text`, and whether that is all of it.
fn head(text: &str) -> (&str, bool) {
    let mut end = text.len().min(HEAD);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    #[cfg(test)]
    EXAMINED.set(EXAMINED.get() + end);
    (&text[..end], end == text.len())
}

/// Whether the JSON value `value` starts is empty, null, false or zero.
fn is_empty_value(value: &str) -> bool {
    let (value, whole) = head(value);
    // A string a cut line left open may have gone on to say something.
    if let Some(inner) = value.strip_prefix('"') {
        return inner
            .split_once('"')
            .is_some_and(|(text, _)| is_one_of(text, &NOTHING));
    }
    if let Some(inner) = value.strip_prefix('[') {
        return inner.trim_start().starts_with(']');
    }
    if let Some(inner) = value.strip_prefix('{') {
        return inner.trim_start().starts_with('}');
    }
    match value.find([',', '}', ']', ' ', '\t']) {
        Some(end) => is_one_of(&value[..end], &NOTHING),
        None => whole && is_one_of(value, &NOTHING),
    }
}

/// The severity of a JSON line: from its own level fields, else from the words of its message
/// and error fields. What a nested object holds is data the line is about, and a line with
/// none of those fields states nothing.
fn json_severity(text: &str) -> Classification {
    let mut stated = Stated::default();
    let after = json_fields(text, |key, value| {
        if key == "v" {
            stated.verbosity = true;
        } else if is_level_key(key) {
            stated.read(string_value(value).unwrap_or_else(|| {
                let digits = value.bytes().take_while(u8::is_ascii_digit).count();
                &value[..digits]
            }));
        }
    });
    if let Some(severity) = stated.severity() {
        return Classification::stated(severity);
    }
    let mut judged = from_words(after);
    json_fields(text, |key, value| {
        if judged.severity == Severity::Error {
            // Nothing more can change it.
        } else if is_error_key(key) {
            if !is_empty_value(value) {
                judged = judged.max(Classification::stated(Severity::Error));
            }
        } else if is_message_key(key)
            && let Some(message) = string_value(value)
        {
            // Each line inside the message is read as one, and its escape joins no word.
            for line in message
                .split("\\n")
                .flat_map(|part| part.split("\\t"))
                .flat_map(|part| part.split("\\r"))
            {
                judged = judged.max(from_words(line));
            }
        }
    });
    stated.judge(judged)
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

/// The level fields of a logfmt line. Only `key=value` pairs and timestamps may stand before
/// one: `ERROR could not set level=debug` or `built with -O level=3` is prose, and its words
/// decide.
fn logfmt_level(text: &str) -> Stated {
    let bytes = text.as_bytes();
    let mut stated = Stated::default();
    let mut at = skip_spaces(bytes, 0);
    while at < bytes.len() {
        let key_end = bytes[at..]
            .iter()
            .position(|b| matches!(b, b' ' | b'\t' | b'='))
            .map_or(bytes.len(), |n| at + n);
        let paired = bytes.get(key_end) == Some(&b'=') && key_end > at;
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
        let key = &text[at..key_end];
        if key == "v" {
            stated.verbosity = true;
        } else if is_level_key(key) {
            stated.read(value);
        }
        at = skip_spaces(bytes, next);
    }
    stated
}

/// Severity from whole words (runs of letters, digits and `_`), for a line that states no
/// level. Case-insensitive: `fatal`, `panic`, and any word ending in `Exception` or `Error` mark
/// an error, `warn` and `warning` a warning, and a non-empty `err` or `errors` pair an error.
/// `critical`, `crit`, `alert`, `emerg`, `emergency`, `err`, `dpanic` and `severe` mark an
/// error only where they stand as the line's level ([`stands_as_level`]), as logrus' `ERRO`,
/// `FATA` and `PANI` do before `[`. An error wins over a warning. An error key whose whole
/// value is empty ([`says_none`]) and "no error found" do not count. `info`, `debug`, `trace`
/// and `notice` state an ordinary line only where they stand as its level: anywhere else they
/// decide nothing. The word right after a time and a thread's name stands at the start too
/// ([`thread_name_end`]).
fn from_words(text: &str) -> Classification {
    let word_char = |c: char| c.is_alphanumeric() || c == '_';
    let mut severity = Severity::Normal;
    let mut known = false;
    let mut previous = "";
    // Only timestamps and other numbers came before.
    let mut leading = true;
    // Where the thread's name after the time ends, until the word after it is read.
    let mut thread_end: Option<usize> = None;
    let mut rest = text;
    while let Some(start) = rest.find(word_char) {
        let tail = &rest[start..];
        let end = tail.find(|c| !word_char(c)).unwrap_or(tail.len());
        let (word, after) = tail.split_at(end);
        let before = &text[..text.len() - tail.len()];
        // A thread's name says nothing of the line when the level follows it.
        if leading
            && !word.starts_with(|c: char| c.is_ascii_digit())
            && let Some(end) = thread_name_end(before, tail)
            && names_no_level(&text[..end])
            && starts_with_level(&text[end..])
        {
            leading = false;
            thread_end = Some(end);
            rest = &text[end..];
            continue;
        }
        let after_thread = thread_end
            .take_if(|end| before.len() >= *end)
            .is_some_and(|end| !known && before[end..].trim().is_empty());
        let leads = leading || after_thread;
        let logrus = after.starts_with('[');
        if is_error_word(word) {
            if !says_none(before, word, after) && !denied(previous, word, after) {
                return Classification::stated(Severity::Error);
            }
        } else if (logrus && matches!(word, "ERRO" | "FATA" | "PANI"))
            || (after.starts_with('=')
                && is_one_of(word, &["err", "errors"])
                && !says_none(before, word, after))
            || (is_one_of(
                word,
                &[
                    "critical",
                    "crit",
                    "alert",
                    "emerg",
                    "emergency",
                    "err",
                    "dpanic",
                    "severe",
                ],
            ) && stands_as_level(before, word, after, leads))
        {
            return Classification::stated(Severity::Error);
        } else if is_one_of(word, &["warn", "warning"]) {
            severity = Severity::Warning;
            known = true;
        } else if (is_one_of(word, &["info", "debug", "trace", "notice"])
            || (logrus && matches!(word, "DEBU" | "TRAC")))
            && stands_as_level(before, word, after, leads)
        {
            known = true;
        }
        if leading && !word.starts_with(|c: char| c.is_ascii_digit()) {
            leading = false;
            thread_end = thread_name_end(before, tail);
        }
        previous = word;
        rest = after;
    }
    Classification { severity, known }
}

/// Where the thread's name ends in a line such as logback's `12:00:00 [main] INFO …`: one word in
/// brackets, padded or not, after a time. `before` and `tail` are the line's text on either side
/// of the first word that is not a number. Without a time the brackets are ordinary text. Called
/// at most twice for a line, so it may read all of it.
fn thread_name_end(before: &str, tail: &str) -> Option<usize> {
    let (time, opened) = before.split_at(before.rfind('[')?);
    let start = opened[1..].trim_start();
    let close = tail.find(']')?;
    let one_word = !start.contains(|c: char| c.is_whitespace() || c == ']')
        && !tail[..close].trim_end().contains(char::is_whitespace);
    (one_word && time.split_whitespace().any(is_time)).then(|| before.len() + close + 1)
}

/// Whether the brackets `text` ends with hold something else than a level (`[crit]`, or Apache's
/// `[core:crit]`).
fn names_no_level(text: &str) -> bool {
    let name = text.trim_end_matches(']').trim_end();
    let name = name.rsplit(['[', ':']).next().unwrap_or(name).trim_start();
    // `named_level` would read `error-handler` as slog's `ERROR-1`.
    name.contains('-') || named_level(name).is_none()
}

/// Whether `text` starts with a level in capitals.
fn starts_with_level(text: &str) -> bool {
    let text = text.trim_start();
    let end = text
        .find(|c: char| !c.is_ascii_uppercase())
        .unwrap_or(text.len());
    let ends = !text[end..].starts_with(|c: char| c.is_alphanumeric() || c == '_');
    ends && named_level(&text[..end]).is_some()
}

/// Whether `word` is a time of day such as `12:00`, `12:00:00,123` or `12:00:00.5+02:00`, alone or
/// with a date joined before it, in brackets or not. An address (`10.0.0.1:8080`) is none.
fn is_time(word: &str) -> bool {
    let word = word.trim_matches(['[', ']', '(', ')']);
    let Some(hour) = word.find(':').and_then(|colon| colon.checked_sub(2)) else {
        return false;
    };
    let Some((date, time)) = word.split_at_checked(hour) else {
        return false;
    };
    let is_date = date.strip_suffix(['T', '-', '_', '/']).is_some_and(|date| {
        date.contains(['-', '/'])
            && date
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'-' | b'/'))
    });
    (date.is_empty() || is_date) && is_time_of_day(time)
}

/// `HH:MM`, then maybe seconds, a fraction and a zone, and nothing else.
fn is_time_of_day(text: &str) -> bool {
    /// `text` after two digits that count below `limit`.
    fn pair(text: &str, limit: u8) -> Option<&str> {
        let (digits, rest) = text.split_at_checked(2)?;
        let two = digits.bytes().all(|b| b.is_ascii_digit());
        (two && digits.parse::<u8>().is_ok_and(|n| n < limit)).then_some(rest)
    }
    let Some(mut rest) = pair(text, 24)
        .and_then(|rest| rest.strip_prefix(':'))
        .and_then(|rest| pair(rest, 60))
    else {
        return false;
    };
    if let Some(seconds) = rest.strip_prefix(':') {
        let Some(after) = pair(seconds, 61) else {
            return false;
        };
        rest = after;
    }
    if let Some(fraction) = rest.strip_prefix(['.', ',']) {
        rest = fraction.trim_start_matches(|c: char| c.is_ascii_digit());
        if rest.len() == fraction.len() {
            return false;
        }
    }
    match rest.strip_prefix(['+', '-']) {
        Some(zone) => pair(zone, 24)
            .map(|rest| rest.strip_prefix(':').unwrap_or(rest))
            .is_some_and(|rest| rest.is_empty() || pair(rest, 60) == Some("")),
        None => rest.is_empty() || rest == "Z",
    }
}

/// `[crit]`, or Apache's `[core:crit]`.
fn is_bracketed(before: &str, after: &str) -> bool {
    before.ends_with(['[', ':']) && after.starts_with(']')
}

/// Whether `word` is where a line states its level rather than in running text: in brackets,
/// or in capitals at the start (`CRITICAL:root:`) or between `|` or `-` separators.
fn stands_as_level(before: &str, word: &str, after: &str, leading: bool) -> bool {
    if is_bracketed(before, after) {
        return true;
    }
    if word.bytes().any(|b| b.is_ascii_lowercase()) {
        return false;
    }
    let separated = |separator: char| {
        before.trim_end().ends_with(separator) && after.trim_start().starts_with(separator)
    };
    // A quote opens something said, such as a request line, not the line's level.
    (leading && !before.ends_with('"')) || separated('|') || separated('-')
}

fn is_error_word(word: &str) -> bool {
    is_one_of(word, &["fatal", "panic"])
        || ends_with_ignore_ascii_case(word, "error")
        || ends_with_ignore_ascii_case(word, "exception")
}

fn ends_with_ignore_ascii_case(word: &str, suffix: &str) -> bool {
    let (w, s) = (word.as_bytes(), suffix.as_bytes());
    w.len() >= s.len() && w[w.len() - s.len()..].eq_ignore_ascii_case(s)
}

/// Whether `word` is an error field's name, as a JSON (`"error": null`) or logfmt
/// (`error=nil`) key, and its whole value says there is none. An exception's name
/// (`KeyError: None`) is no such field, and `error = permission denied` no such value.
fn says_none(before: &str, word: &str, after: &str) -> bool {
    if !is_one_of(word, &["error", "err", "errors", "hasError"]) {
        return false;
    }
    if before.ends_with('"')
        && let Some(rest) = after.strip_prefix('"')
    {
        let (start, _) = head(rest);
        return start.trim_start().strip_prefix(':').is_some_and(|value| {
            // The value as far as the line goes, not only as far as was read here.
            let value = &rest[start.len() - value.trim_start().len()..];
            !value.is_empty() && is_empty_value(value)
        });
    }
    let Some(value) = after.strip_prefix('=') else {
        return false;
    };
    let (value, whole) = head(value);
    let (empty, rest) = if let Some(quoted) = value.strip_prefix('"') {
        match quoted.split_once('"') {
            Some((text, rest)) => (is_one_of(text, &NOTHING), rest),
            None => return false,
        }
    } else if let Some(rest) = value
        .strip_prefix("[]")
        .or_else(|| value.strip_prefix("{}"))
    {
        (true, rest)
    } else {
        let end = value.find([' ', '\t']).unwrap_or(value.len());
        let token = value[..end].trim_end_matches([',', ';', ')']);
        // `error= x` is not an empty value; `error=` at the end of a line is.
        let stated = !token.is_empty() || (whole && value.trim().is_empty());
        (stated && is_one_of(token, &NOTHING), &value[end..])
    };
    // Nothing more, or the next pair: `error=none of the replicas answered` is an error.
    let rest = rest.trim_start_matches([' ', '\t', ',', ';', ')']);
    let next = rest.split([' ', '\t']).next().unwrap_or_default();
    empty && ((whole && next.is_empty()) || next.contains('='))
}

/// "No error found", "no error" at the end of a line.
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
            (r#"{"severity":"critical","level":"info"}"#, Error, true),
            // Cut off mid-line: the level before the cut still counts.
            (r#"{"level":"error","msg":"a very lo"#, Error, true),
            // A nested or quoted level is not the line's.
            (r#"{"alert":{"level":"crit"},"msg":"ok"}"#, Normal, false),
            (r#"{"msg":"set \"level\":\"crit\""}"#, Normal, false),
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
            (r#"msg="use level=crit" ok=1"#, Normal, false),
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
            ("all good", Normal, false),
            ("", Normal, false),
        ]);
    }

    /// Formats met in the wild: the line, its severity, and whether it states a level (a line
    /// that does not is counted by a severity filter that leaves it out).
    // covers UP-43
    #[test]
    fn each_known_format_reads_as_it_should() {
        check(&[
            // Exception names are never empty fields.
            ("java.lang.NullPointerException: null", Error, true),
            ("DEBUG KeyError: None", Error, true),
            ("INFO ValueError: 0", Error, true),
            ("lastError: nil", Error, true),
            // An error field is empty only as a whole.
            (r#"done "error":null"#, Normal, false),
            (r#"done "error" : null, "n": 1"#, Normal, false),
            (r#"done "error":[]"#, Normal, false),
            (r#"done "error":{}"#, Normal, false),
            (r#"done "error":"""#, Normal, false),
            ("done hasError=false", Normal, false),
            ("done error= ", Normal, false),
            ("done error=nil retries=1", Normal, false),
            (r#"done error="" x=1"#, Normal, false),
            (r#"error="nil pointer dereference""#, Error, true),
            (r#"error="0 of 3 nodes are available""#, Error, true),
            ("error=none of the replicas answered", Error, true),
            ("upload failed, error = permission denied", Error, true),
            ("upload failed, error= permission denied", Error, true),
            ("error: none of the replicas answered", Error, true),
            ("error=timeout", Error, true),
            ("Error:", Error, true),
            ("error: 0x1f", Error, true),
            ("no error found", Normal, false),
            ("finished, no error", Normal, false),
            ("there is no error handler", Error, true),
            // The most severe of the levels stated.
            (r#"{"level":40,"levelname":"ERROR"}"#, Error, true),
            (r#"{"levelname":"WARNING","level":50}"#, Error, true),
            (r#"{"level":"info","severity":"error"}"#, Error, true),
            (r#"{"severity":"info","log.level":"warn"}"#, Warning, true),
            ("level=info severity=crit", Error, true),
            ("level=warn lvl=info", Warning, true),
            // A JSON line with no level: its message and error fields.
            (
                r#"{"template":{"level":"error"},"msg":"saved"}"#,
                Normal,
                false,
            ),
            (r#"{"template":{"level":"error"}}"#, Normal, false),
            (r#"{"note":"panic"}"#, Normal, false),
            (r#"{"msg":"request failed: TimeoutError"}"#, Error, true),
            (r#"{"message":"x\nFATAL y"}"#, Error, true),
            (r#"{"log":"WARN slow\n","stream":"stderr"}"#, Warning, true),
            (
                r#"{"msg":"sync","error":"connection refused"}"#,
                Error,
                true,
            ),
            (r#"{"msg":"sync","err":{"code":5}}"#, Error, true),
            (r#"{"msg":"sync","error" : null}"#, Normal, false),
            (r#"{"msg":"sync","errors":[]}"#, Normal, false),
            (
                r#"{"msg":"sync","error":"nil pointer dereference"}"#,
                Error,
                true,
            ),
            (r#"{"msg":"cut off in an err"#, Normal, false),
            (r#"{"a":1} ERROR after it"#, Error, true),
            ("{main} ERROR boom", Error, true),
            // A level word where a level stands.
            ("CRITICAL:root:disk full", Error, true),
            ("2024/01/01 12:00:00 [crit] 7#7: x", Error, true),
            ("[alert] x", Error, true),
            ("[emerg] bind() failed", Error, true),
            ("[core:crit] x", Error, true),
            ("2024-01-01 12:00:00 - app - CRITICAL - x", Error, true),
            ("12:00 | EMERG | x", Error, true),
            ("alert template saved", Normal, false),
            ("the critical path", Normal, false),
            ("saved the ALERT rule", Normal, false),
            ("[notice] started", Normal, true),
            ("ERRO[0000] failed", Error, true),
            ("FATA[0001] x", Error, true),
            ("PANI[0001] x", Error, true),
            ("WARN[0001] x", Warning, true),
            ("DEBU[0001] x", Normal, true),
            ("ERRO of judgement", Normal, false),
            // A low number is syslog's, unless the line counts verbosity.
            (r#"{"level":0,"msg":"x"}"#, Error, true),
            (r#"{"level":0,"v":0,"msg":"x"}"#, Normal, false),
            (r#"{"v":2,"level":2,"msg":"x"}"#, Normal, false),
            (r#"{"level":0,"v":0,"levelname":"info"}"#, Normal, true),
            ("level=0 v=1 msg=x", Normal, false),
            // A harmless level counts only where it stands as one.
            (
                r#"msg="failed to load DEBUG configuration" err="permission denied""#,
                Error,
                true,
            ),
            (r#""TRACE /api HTTP/1.1" 500"#, Normal, false),
            ("loaded the INFO page", Normal, false),
            ("see the notice board", Normal, false),
            ("2024-01-01 12:00:00 - app - INFO - x", Normal, true),
            // A logfmt error field with something in it, and no level.
            (r#"msg=upload err="permission denied""#, Error, true),
            ("msg=x err=EOF", Error, true),
            ("msg=x errors=3", Error, true),
            ("msg=x err=nil", Normal, false),
            (r#"msg=x err="" n=1"#, Normal, false),
            ("level=info err=EOF", Normal, true),
            // Level values: coloured, a number as a string, or not understood.
            (
                r#"{"level":"\u001b[31mERROR\u001b[0m","msg":"x"}"#,
                Error,
                true,
            ),
            (
                r#"{"level":"\u001b[34mINFO\u001b[0m","msg":"x"}"#,
                Normal,
                true,
            ),
            (r#"{"level":"loud","msg":"INFO ready"}"#, Normal, false),
            (r#"{"level":"loud","msg":"[info] ready"}"#, Normal, false),
            (r#"{"level":"loud","msg":"WARN slow"}"#, Warning, true),
            (r#"level=loud msg="[info] ready""#, Normal, false),
            (r#"{"level":"50"}"#, Error, true),
            (r#"{"level":"30","msg":"x"}"#, Normal, true),
            (r#"level="50" msg=x"#, Error, true),
            // A timestamp before the pairs changes nothing.
            ("2026/12/22 10:11:12 level=50 msg=x", Error, true),
            ("2026/12/22 10:11:12 level=30 msg=x", Normal, true),
            // More words that stand as a level.
            ("DPANIC bad state", Error, true),
            ("[severe] x", Error, true),
            ("2024-01-01 12:00:00 EMERGENCY x", Error, true),
            ("a severe storm, dpanic and emergency exits", Normal, false),
        ]);
    }

    // covers UP-43: logback's usual line names its thread in brackets between the time and the
    // level.
    #[test]
    fn a_thread_name_may_stand_between_the_time_and_the_level() {
        check(&[
            ("12:00:00 [main] INFO com.example.App - up", Normal, true),
            ("12:00:00.123 [main] DEBUG c.e.App - x", Normal, true),
            (
                "2024-05-01 12:00:00,123 [http-nio-8080-exec-1] INFO  c.e.App - x",
                Normal,
                true,
            ),
            (
                "2024-05-01T12:00:00Z [1-worker] TRACE c.e.App - x",
                Normal,
                true,
            ),
            ("[12:00:00] [main] INFO ready", Normal, true),
            ("12:00:00 [main] SEVERE c.e.App - down", Error, true),
            ("12:00:00 [main] WARN c.e.App - slow", Warning, true),
            ("12:00:00 [main] ERROR c.e.App - down", Error, true),
            // A name padded to a fixed width is one word too.
            ("12:00:00 [      main] INFO  c.e.App - x", Normal, true),
            ("12:00:00 [main      ] DEBUG c.e.App - x", Normal, true),
            ("12:00:00 [  1-worker  ] INFO x", Normal, true),
            ("[2024-05-01 12:00:00,123] [main] INFO x", Normal, true),
            ("2024-05-01T12:00:00.5+02:00 [main] INFO x", Normal, true),
            ("12:00:00 [a  b] INFO x", Normal, false),
            // A level word in the thread's name is not the line's level, which follows it.
            ("12:00:00 [error-handler] INFO c.e.App - x", Normal, true),
            ("12:00:00 [warn-pool-1] DEBUG c.e.App - x", Normal, true),
            ("12:00:00 [error-handler] WARN c.e.App - x", Warning, true),
            ("12:00:00 [info-pool] ERROR c.e.App - x", Error, true),
            (
                "12:00:00 [error-handler] INFO failed: IOException",
                Error,
                true,
            ),
            ("12:00:00 [error-handler] stopped", Error, true),
            ("12:00:00 [error] INFO x", Error, true),
            ("[error-handler] INFO x", Error, true),
            // An address, a ratio or a count is no time.
            ("10.0.0.1:8080 [audit] ALERT rule saved", Normal, false),
            ("10.0.0.10:20 [audit] ALERT rule saved", Normal, false),
            ("10:8080 [audit] ALERT rule saved", Normal, false),
            ("99:99 [audit] ALERT rule saved", Normal, false),
            ("1:23 [audit] ALERT rule saved", Normal, false),
            // Without a time before it, or with more than one word, the brackets are ordinary text.
            ("[main] error handling enabled", Error, true),
            ("[main] INFO page loaded", Normal, false),
            ("7 [main] INFO page loaded", Normal, false),
            ("12:00:00 [the main page] INFO x", Normal, false),
            ("12:00:00 [main INFO x", Normal, false),
            ("12:00:00 loaded [main] INFO x", Normal, false),
            // Only the word right after the brackets, in capitals, and nothing inside them.
            ("12:00:00 [main] the INFO page", Normal, false),
            ("12:00:00 [main] info page loaded", Normal, false),
            (r#"12:00:00 [main] "TRACE /api" 200"#, Normal, false),
            ("12:00:00 [main] [worker] INFO x", Normal, false),
            ("12:00:00 [pool.ALERT.1] saved", Normal, false),
            // A level in the brackets is the line's: the word after it is not another.
            ("12:00:00 [notice] ALERT rule saved", Normal, true),
            ("12:00:00 [crit] INFO x", Error, true),
        ]);
    }

    /// The longest lines a buffer keeps, in the shapes that make each lookup read furthest.
    fn long_lines() -> [String; 5] {
        let fill = |unit: &str| unit.repeat(super::super::MAX_LINE_BYTES / unit.len());
        [
            format!(r#"{{"a":[{}],"level":"crit"}}"#, fill(r#"{"b":"c\"d"},"#)),
            format!("{} level=err", fill("k=v ")),
            format!("{} error", fill("error=nil ")),
            fill("{\"\\"),
            format!("12:00:00 {}", fill("[a] ")),
        ]
    }

    // covers UP-43
    #[test]
    fn the_longest_lines_are_read_to_the_end() {
        let [json, logfmt, words, broken, threads] = long_lines();
        check(&[
            (&json, Error, true),
            (&logfmt, Error, true),
            (&words, Error, true),
            (&broken, Normal, false),
            (&threads, Normal, false),
        ]);
    }

    // covers UP-43: a long line naming an error field over and over, with nothing between, is
    // still read in linear work.
    #[test]
    fn many_error_fields_are_each_read_only_at_their_start() {
        for (open, unit) in [
            ("", r#"error="""#),
            ("", r#""error":"""#),
            ("{", r#""err":0"#),
        ] {
            let repeats = super::super::MAX_LINE_BYTES / unit.len();
            let line = format!("{open}{}", unit.repeat(repeats));
            EXAMINED.set(0);
            severity_of(&line);
            let examined = EXAMINED.get();
            assert!(examined > 0, "{unit}");
            assert!(examined <= 2 * HEAD * repeats, "{unit}: {examined}");
        }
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
