//! Durations written as Go writes them, which is what Docker's flags and messages use.
use std::time::Duration;

const SECOND: u128 = 1_000_000_000;

/// Go's `time.ParseDuration`, without negative values: `300ms`, `1h30m`, `1.5s`, or `0`.
pub fn parse_duration(s: &str) -> Result<Duration, String> {
    let invalid = || format!("time: invalid duration {s:?}");
    let mut rest = s.strip_prefix('+').unwrap_or(s);
    if rest == "0" {
        return Ok(Duration::ZERO);
    }
    if rest.is_empty() {
        return Err(invalid());
    }
    let digits = |t: &str| t.find(|c: char| !c.is_ascii_digit()).unwrap_or(t.len());
    let mut total: u128 = 0;
    while !rest.is_empty() {
        let (whole, after) = rest.split_at(digits(rest));
        let (fraction, after) = match after.strip_prefix('.') {
            Some(t) => t.split_at(digits(t)),
            None => ("", after),
        };
        if whole.is_empty() && fraction.is_empty() {
            return Err(invalid());
        }
        let end = after.find(|c: char| c == '.' || c.is_ascii_digit()).unwrap_or(after.len());
        let (unit, after) = after.split_at(end);
        let scale: u128 = match unit {
            "" => return Err(format!("time: missing unit in duration {s:?}")),
            "ns" => 1,
            "us" | "\u{b5}s" | "\u{3bc}s" => 1_000,
            "ms" => 1_000_000,
            "s" => SECOND,
            "m" => 60 * SECOND,
            "h" => 3600 * SECOND,
            _ => return Err(format!("time: unknown unit {unit:?} in duration {s:?}")),
        };
        let whole: u128 = if whole.is_empty() { 0 } else { whole.parse().map_err(|_| invalid())? };
        // Digits past the 18th are below a nanosecond in every unit.
        let fraction = &fraction[..fraction.len().min(18)];
        let part = if fraction.is_empty() {
            0
        } else {
            fraction.parse::<u128>().map_err(|_| invalid())? * scale / 10u128.pow(fraction.len() as u32)
        };
        total = whole.checked_mul(scale).and_then(|v| v.checked_add(part)?.checked_add(total)).ok_or_else(invalid)?;
        if total > i64::MAX as u128 {
            return Err(invalid());
        }
        rest = after;
    }
    Ok(Duration::from_nanos(total as u64))
}

/// Go's `Duration.String()`.
pub fn format_duration(d: Duration) -> String {
    let ns = d.as_nanos();
    if ns == 0 {
        return "0s".into();
    }
    // v / unit, with the fraction's trailing zeros trimmed.
    let frac = |v: u128, unit: u128| {
        let (whole, rest) = (v / unit, v % unit);
        if rest == 0 {
            return whole.to_string();
        }
        let width = unit.ilog10() as usize;
        format!("{whole}.{}", format!("{rest:0width$}").trim_end_matches('0'))
    };
    if ns < 1_000 {
        return format!("{ns}ns");
    }
    if ns < 1_000_000 {
        return format!("{}\u{b5}s", frac(ns, 1_000));
    }
    if ns < SECOND {
        return format!("{}ms", frac(ns, 1_000_000));
    }
    let (min, s) = (ns / (60 * SECOND), format!("{}s", frac(ns % (60 * SECOND), SECOND)));
    match (min / 60, min % 60) {
        (0, 0) => s,
        (0, m) => format!("{m}m{s}"),
        (h, m) => format!("{h}h{m}m{s}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: u64 = 1_000_000_000;

    #[test]
    fn parses_go_durations() {
        for (text, ns) in [
            ("0", 0),
            ("+0", 0),
            ("0s", 0),
            ("1s", S),
            ("1m30s", 90 * S),
            ("500ms", S / 2),
            ("1.5h", 5400 * S),
            (".5s", S / 2),
            ("1.s", S),
            ("+2s", 2 * S),
            ("1h2m3.004s", 3723 * S + 4_000_000),
            ("10us", 10_000),
            ("10\u{b5}s", 10_000),
            ("10\u{3bc}s", 10_000),
            ("7ns", 7),
            ("1.0000000000000000000000001s", S),
            ("9223372036854775807ns", i64::MAX as u64),
        ] {
            assert_eq!(parse_duration(text), Ok(Duration::from_nanos(ns)), "{text}");
        }
    }

    #[test]
    fn rejects_bad_durations() {
        for text in [
            "",
            "+",
            "s",
            ".s",
            "-1s",
            "1.s.s",
            "9223372036854775808ns",
            "3000000h",
            "99999999999999999999999999999999999999999s",
        ] {
            assert_eq!(parse_duration(text), Err(format!("time: invalid duration \"{text}\"")));
        }
        for text in ["1", "1.5", "1h30"] {
            assert_eq!(parse_duration(text), Err(format!("time: missing unit in duration \"{text}\"")));
        }
        for (text, unit) in [("1x", "x"), ("1 s", " s"), ("1sec", "sec"), ("1s2d", "d")] {
            assert_eq!(parse_duration(text), Err(format!("time: unknown unit \"{unit}\" in duration \"{text}\"")));
        }
    }

    #[test]
    fn formats_like_go_and_round_trips() {
        for (ns, text) in [
            (0, "0s"),
            (7, "7ns"),
            (1_500, "1.5\u{b5}s"),
            (500_000_000, "500ms"),
            (1_500_000, "1.5ms"),
            (S, "1s"),
            (S + S / 2, "1.5s"),
            (90 * S, "1m30s"),
            (3600 * S, "1h0m0s"),
            (7384 * S + 5_000_000, "2h3m4.005s"),
        ] {
            let d = Duration::from_nanos(ns);
            assert_eq!(format_duration(d), text);
            assert_eq!(parse_duration(text), Ok(d), "{text}");
        }
    }
}
