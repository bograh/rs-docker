//! Output formatting for the CLI: tables, human-readable sizes and durations, and the
//! parsing of size flags such as `--memory`.
use std::time::{SystemTime, UNIX_EPOCH};

use tug_api::container::{ContainerState, ContainerStatus, HealthStatus, PortMapping};

const NANOS_PER_SEC: u64 = 1_000_000_000;

pub use tug_api::size::parse_memory;

/// Decimal size with three significant digits, as Docker prints it: `999B`, `1.5kB`,
/// `7.8MB`, `123MB`.
pub fn human_size(bytes: u64) -> String {
    scaled(bytes as f64, 1000.0, &["B", "kB", "MB", "GB", "TB", "PB", "EB"])
}

/// Binary size, as `docker stats` prints memory: `512KiB`, `12.3MiB`.
pub fn human_size_binary(bytes: u64) -> String {
    scaled(bytes as f64, 1024.0, &["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"])
}

fn scaled(mut v: f64, base: f64, units: &[&str]) -> String {
    let mut i = 0;
    loop {
        let text = three_significant(v);
        // `999.7` rounds to "1000": move up a unit instead.
        let rounded: f64 = text.parse().unwrap_or(v);
        if rounded < base || i + 1 == units.len() {
            return format!("{text}{}", units[i]);
        }
        v /= base;
        i += 1;
    }
}

fn three_significant(v: f64) -> String {
    let s = if v >= 100.0 {
        format!("{v:.0}")
    } else if v >= 10.0 {
        format!("{v:.1}")
    } else {
        format!("{v:.2}")
    };
    if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_string() } else { s }
}

/// A duration as Docker words it: `Less than a second`, `3 seconds`, `About a minute`,
/// `5 minutes`, `About an hour`, `2 hours`, `3 days`, `2 weeks`, `3 months`, `2 years`.
pub fn human_duration(ns: u64) -> String {
    let secs = ns / NANOS_PER_SEC;
    let minutes = secs / 60;
    // Hours round to nearest, as Docker does.
    let hours = (ns as f64 / 3.6e12 + 0.5) as u64;
    if secs < 1 {
        "Less than a second".to_string()
    } else if secs == 1 {
        "1 second".to_string()
    } else if secs < 60 {
        format!("{secs} seconds")
    } else if minutes == 1 {
        "About a minute".to_string()
    } else if minutes < 60 {
        format!("{minutes} minutes")
    } else if hours == 1 {
        "About an hour".to_string()
    } else if hours < 48 {
        format!("{hours} hours")
    } else if hours < 24 * 7 * 2 {
        format!("{} days", hours / 24)
    } else if hours < 24 * 30 * 2 {
        format!("{} weeks", hours / 24 / 7)
    } else if hours < 24 * 365 * 2 {
        format!("{} months", hours / 24 / 30)
    } else {
        format!("{} years", hours / 24 / 365)
    }
}

/// `<duration> ago` for an instant `ns` (ns since the epoch) seen at `now_ns`.
pub fn human_ago(ns: u64, now_ns: u64) -> String {
    format!("{} ago", human_duration(now_ns.saturating_sub(ns)))
}

/// The STATUS column of `tug ps`.
pub fn status_text(s: &ContainerState, now_ns: u64) -> String {
    match s.status {
        ContainerStatus::Created => "Created".to_string(),
        ContainerStatus::Running => {
            let up = match s.started_at {
                Some(t) => format!("Up {}", human_duration(now_ns.saturating_sub(t))),
                None => "Up".to_string(),
            };
            match s.health.as_ref().map(|h| h.status) {
                Some(HealthStatus::Starting) => format!("{up} (health: starting)"),
                Some(health) => format!("{up} ({health})"),
                None => up,
            }
        }
        ContainerStatus::Exited => ended_text("Exited", s, now_ns),
        ContainerStatus::Restarting => ended_text("Restarting", s, now_ns),
        ContainerStatus::Dead => "Dead".to_string(),
    }
}

fn ended_text(word: &str, s: &ContainerState, now_ns: u64) -> String {
    let code = s.exit_code.or(s.signal.map(|sig| 128 + sig)).unwrap_or(0);
    match s.finished_at {
        Some(t) => format!("{word} ({code}) {}", human_ago(t, now_ns)),
        None => format!("{word} ({code})"),
    }
}

/// Left-aligned columns separated by at least 3 spaces, one line per row, as Docker's
/// tables. The last column is not padded.
pub fn table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let mut widths: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            let w = cell.chars().count();
            match widths.get_mut(i) {
                Some(cur) => *cur = (*cur).max(w),
                None => widths.push(w),
            }
        }
    }
    let mut out = String::new();
    let mut push_row = |cells: &mut dyn Iterator<Item = &str>| {
        let cells: Vec<&str> = cells.collect();
        let mut line = String::new();
        for (i, cell) in cells.iter().enumerate() {
            line.push_str(cell);
            if i + 1 < cells.len() {
                let pad = widths[i].saturating_sub(cell.chars().count()) + 3;
                line.extend(std::iter::repeat_n(' ', pad));
            }
        }
        out.push_str(line.trim_end());
        out.push('\n');
    };
    push_row(&mut headers.iter().copied());
    for row in rows {
        push_row(&mut row.iter().map(String::as_str));
    }
    out
}

/// The first 12 characters of an ID, without a `sha256:` prefix.
pub fn short_id(id: &str) -> &str {
    let id = id.strip_prefix("sha256:").unwrap_or(id);
    id.get(..12).unwrap_or(id)
}

/// `s` cut to at most `max` characters, ending in `…` when shortened.
pub fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut t: String = s.chars().take(max.saturating_sub(1)).collect();
    t.push('…');
    t
}

/// Current time in ns since the epoch.
pub fn now_ns() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64)
}

/// Parse an RFC 3339 timestamp (`2024-12-04T10:00:00.5Z`, `…+01:00`) into ns since the
/// epoch. `None` for anything malformed or before 1970.
pub fn parse_rfc3339(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        let part = s.get(r)?;
        if part.bytes().all(|c| c.is_ascii_digit()) { part.parse().ok() } else { None }
    };
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || !matches!(b[10], b'T' | b't' | b' ') {
        return None;
    }
    if b[13] != b':' || b[16] != b':' {
        return None;
    }
    let (year, month, day) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (hour, min, sec) = (num(11..13)?, num(14..16)?, num(17..19)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 60 {
        return None;
    }
    let mut i = 19;
    let mut nanos: i64 = 0;
    if b[i] == b'.' {
        i += 1;
        let start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            if i - start < 9 {
                nanos = nanos * 10 + i64::from(b[i] - b'0');
            }
            i += 1;
        }
        let digits = (i - start).min(9);
        if digits == 0 {
            return None;
        }
        nanos *= 10i64.pow(9 - digits as u32);
    }
    let offset_secs = match b.get(i)? {
        b'Z' | b'z' if i + 1 == b.len() => 0,
        sign @ (b'+' | b'-') if i + 6 == b.len() && b[i + 3] == b':' => {
            let off = num(i + 1..i + 3)? * 3600 + num(i + 4..i + 6)? * 60;
            if *sign == b'+' { off } else { -off }
        }
        _ => return None,
    };
    let days = days_from_civil(year, month, day);
    let secs = days * 86_400 + hour * 3600 + min * 60 + sec - offset_secs;
    if secs < 0 {
        return None;
    }
    Some(secs as u64 * NANOS_PER_SEC + nanos as u64)
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `0.0.0.0:8080->80/tcp, 127.0.0.1:53->53/udp`, empty when nothing is published.
pub fn ports_column(ports: &[PortMapping]) -> String {
    ports.iter().map(PortMapping::to_string).collect::<Vec<_>>().join(", ")
}

/// Split a familiar reference into repository and tag (`<none>` when absent).
pub fn repo_and_tag(r: &str) -> (String, String) {
    if let Some((repo, _digest)) = r.split_once('@') {
        return (repo.to_string(), "<none>".to_string());
    }
    let last_slash = r.rfind('/').map_or(0, |i| i + 1);
    match r[last_slash..].rfind(':') {
        Some(i) => (r[..last_slash + i].to_string(), r[last_slash + i + 1..].to_string()),
        None => (r.to_string(), "<none>".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tug_api::container::Health;

    const S: u64 = NANOS_PER_SEC;

    #[test]
    fn parse_memory_units_and_errors() {
        assert_eq!(parse_memory("1048576"), Ok(1_048_576));
        assert_eq!(parse_memory("512m"), Ok(512 << 20));
        assert_eq!(parse_memory("512M"), Ok(512 << 20));
        assert_eq!(parse_memory("512mb"), Ok(512 << 20));
        assert_eq!(parse_memory("1g"), Ok(1 << 30));
        assert_eq!(parse_memory("1G"), Ok(1 << 30));
        assert_eq!(parse_memory("1024k"), Ok(1 << 20));
        assert_eq!(parse_memory("100b"), Ok(100));
        assert_eq!(parse_memory("1.5g"), Ok(3 << 29));
        for bad in ["", "m", "12x", "-1m", "1.2.3m", "abc", "99999999999999999999", "20000000000t"] {
            assert!(parse_memory(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn human_size_is_decimal_with_three_digits() {
        assert_eq!(human_size(0), "0B");
        assert_eq!(human_size(999), "999B");
        assert_eq!(human_size(1500), "1.5kB");
        assert_eq!(human_size(7_800_000), "7.8MB");
        assert_eq!(human_size(123_456_789), "123MB");
        assert_eq!(human_size(999_700), "1MB");
        assert_eq!(human_size_binary(16 << 20), "16MiB");
    }

    #[test]
    fn human_ago_buckets() {
        let now = 1_700_000_000 * S;
        assert_eq!(human_ago(now, now), "Less than a second ago");
        assert_eq!(human_ago(now + 5 * S, now), "Less than a second ago");
        assert_eq!(human_ago(now - S, now), "1 second ago");
        assert_eq!(human_ago(now - 3 * S, now), "3 seconds ago");
        assert_eq!(human_ago(now - 90 * S, now), "About a minute ago");
        assert_eq!(human_ago(now - 5 * 60 * S, now), "5 minutes ago");
        assert_eq!(human_ago(now - 3600 * S, now), "About an hour ago");
        assert_eq!(human_ago(now - 2 * 3600 * S, now), "2 hours ago");
        assert_eq!(human_ago(now - 3 * 86_400 * S, now), "3 days ago");
        assert_eq!(human_ago(now - 3 * 7 * 86_400 * S, now), "3 weeks ago");
    }

    #[test]
    fn status_text_variants() {
        let now = 1_700_000_000 * S;
        let base = ContainerState {
            status: ContainerStatus::Created,
            pid: None,
            started_at: None,
            finished_at: None,
            exit_code: None,
            signal: None,
            oom_killed: false,
            error: None,
            ip_address: None,
            restart_count: 0,
            manually_stopped: false,
            health: None,
        };
        assert_eq!(status_text(&base, now), "Created");
        let running =
            ContainerState { status: ContainerStatus::Running, started_at: Some(now - 300 * S), ..base.clone() };
        assert_eq!(status_text(&running, now), "Up 5 minutes");
        let exited = ContainerState {
            status: ContainerStatus::Exited,
            exit_code: Some(3),
            finished_at: Some(now - 2 * S),
            ..base.clone()
        };
        assert_eq!(status_text(&exited, now), "Exited (3) 2 seconds ago");
        let restarting = ContainerState { status: ContainerStatus::Restarting, ..exited };
        assert_eq!(status_text(&restarting, now), "Restarting (3) 2 seconds ago");
        let dead = ContainerState { status: ContainerStatus::Dead, ..base };
        assert_eq!(status_text(&dead, now), "Dead");

        let with_health = |status, health| ContainerState {
            status,
            health: Some(Health { status: health, ..Health::starting() }),
            ..running.clone()
        };
        for (health, want) in [
            (HealthStatus::Starting, "Up 5 minutes (health: starting)"),
            (HealthStatus::Healthy, "Up 5 minutes (healthy)"),
            (HealthStatus::Unhealthy, "Up 5 minutes (unhealthy)"),
        ] {
            assert_eq!(status_text(&with_health(ContainerStatus::Running, health), now), want);
        }
        let stale = with_health(ContainerStatus::Exited, HealthStatus::Unhealthy);
        assert_eq!(status_text(&stale, now), "Exited (0)");
    }

    #[test]
    fn table_aligns_columns() {
        let rows = vec![
            vec!["abc".to_string(), "x".to_string(), "last".to_string()],
            vec!["a".to_string(), "longer".to_string(), "".to_string()],
        ];
        let out = table(&["ID", "NAME", "STATUS"], &rows);
        assert_eq!(out, "ID    NAME     STATUS\nabc   x        last\na     longer\n");
    }

    #[test]
    fn short_id_strips_prefix() {
        assert_eq!(short_id("sha256:0123456789abcdef"), "0123456789ab");
        assert_eq!(short_id("0123456789abcdef"), "0123456789ab");
        assert_eq!(short_id("abc"), "abc");
        assert_eq!(truncate("sh -c 'echo hello world'", 10), "sh -c 'ec…");
    }

    #[test]
    fn rfc3339_parses_known_instants() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339("2024-12-04T10:00:00.123456789Z"), Some(1_733_306_400_123_456_789));
        assert_eq!(parse_rfc3339("2024-12-04T11:00:00.5+01:00"), Some(1_733_306_400_500_000_000));
        assert_eq!(parse_rfc3339("nope"), None);
        assert_eq!(parse_rfc3339("1969-12-31T23:59:59Z"), None);
    }

    #[test]
    fn ps_ports_column_formats() {
        assert_eq!(ports_column(&[]), "");
        let ports: Vec<PortMapping> = ["8080:80", "127.0.0.1:53:53/udp"].iter().map(|p| p.parse().unwrap()).collect();
        assert_eq!(ports_column(&ports), "0.0.0.0:8080->80/tcp, 127.0.0.1:53->53/udp");
    }

    #[test]
    fn repo_and_tag_split() {
        assert_eq!(repo_and_tag("alpine:3.20"), ("alpine".into(), "3.20".into()));
        assert_eq!(repo_and_tag("localhost:5000/a/b:1"), ("localhost:5000/a/b".into(), "1".into()));
        assert_eq!(repo_and_tag("localhost:5000/a"), ("localhost:5000/a".into(), "<none>".into()));
        assert_eq!(repo_and_tag("<none>:<none>"), ("<none>".into(), "<none>".into()));
    }
}
