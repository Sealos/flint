//! Go's duration text (`1h`, `15m`, `1h30m0s`, `0`, `1.5h`, `300ms`), as the operator's
//! `metav1.Duration` fields hold it.

use k8s_openapi::jiff::SignedDuration;

/// Parses a Go duration. `None` when the text is not one. A value past what a
/// [`SignedDuration`] holds in nanoseconds (about 292 years) saturates.
pub(crate) fn parse_go_duration(text: &str) -> Option<SignedDuration> {
    let (negative, mut rest) = match text.as_bytes().first()? {
        b'-' => (true, &text[1..]),
        b'+' => (false, &text[1..]),
        _ => (false, text),
    };
    if rest == "0" {
        return Some(SignedDuration::ZERO);
    }
    if rest.is_empty() {
        return None;
    }
    let mut nanos: f64 = 0.0;
    while !rest.is_empty() {
        let number_end = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(rest.len());
        let number = &rest[..number_end];
        if number.is_empty() || number == "." || number.matches('.').count() > 1 {
            return None;
        }
        let value: f64 = number.parse().ok()?;
        rest = &rest[number_end..];
        let unit_end = rest
            .find(|c: char| c.is_ascii_digit() || c == '.')
            .unwrap_or(rest.len());
        let scale = match &rest[..unit_end] {
            "ns" => 1.0,
            "us" | "µs" | "μs" => 1e3,
            "ms" => 1e6,
            "s" => 1e9,
            "m" => 60e9,
            "h" => 3600e9,
            _ => return None,
        };
        rest = &rest[unit_end..];
        nanos += value * scale;
    }
    let nanos = if negative { -nanos } else { nanos };
    // `as` saturates at the bounds of i64.
    Some(SignedDuration::from_nanos(nanos.round() as i64))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(s: i64) -> Option<SignedDuration> {
        Some(SignedDuration::from_secs(s))
    }

    #[test]
    fn parses_what_the_operator_writes() {
        assert_eq!(parse_go_duration("1h0m0s"), secs(3600));
        assert_eq!(parse_go_duration("1h"), secs(3600));
        assert_eq!(parse_go_duration("15m"), secs(900));
        assert_eq!(parse_go_duration("1h30m"), secs(5400));
        assert_eq!(parse_go_duration("10s"), secs(10));
        assert_eq!(parse_go_duration("1.5h"), secs(5400));
        assert_eq!(
            parse_go_duration("300ms"),
            Some(SignedDuration::from_millis(300))
        );
        assert_eq!(
            parse_go_duration("2us"),
            Some(SignedDuration::from_micros(2))
        );
        assert_eq!(parse_go_duration("0"), Some(SignedDuration::ZERO));
        assert_eq!(parse_go_duration("0s"), Some(SignedDuration::ZERO));
        assert_eq!(parse_go_duration("-5m"), secs(-300));
    }

    #[test]
    fn refuses_what_is_not_a_duration() {
        for text in [
            "", "-", "h", "1", "5x", "1h5", "1..5h", ".h", "one hour", "1 h",
        ] {
            assert_eq!(parse_go_duration(text), None, "{text:?}");
        }
    }

    #[test]
    fn saturates_past_the_range() {
        assert_eq!(
            parse_go_duration("99999999999h"),
            Some(SignedDuration::from_nanos(i64::MAX))
        );
    }
}
