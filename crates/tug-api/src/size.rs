//! Sizes as written on the command line.

/// Parse a memory size: a number with an optional binary unit suffix (`b`, `k`, `m`, `g`,
/// `t`, each optionally followed by `b`), case-insensitive. `512m`, `1g`, `1024k`,
/// `1048576`, `1.5g`.
pub fn parse_memory(s: &str) -> Result<u64, String> {
    let err = || format!("invalid size: {s:?} (use a number with an optional b, k, m, g or t suffix)");
    let lower = s.trim().to_ascii_lowercase();
    let split = lower.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(lower.len());
    let (num, unit) = lower.split_at(split);
    if num.is_empty() {
        return Err(err());
    }
    let shift = match unit {
        "" | "b" => 0,
        "k" | "kb" => 10,
        "m" | "mb" => 20,
        "g" | "gb" => 30,
        "t" | "tb" => 40,
        _ => return Err(err()),
    };
    if num.contains('.') {
        let v: f64 = num.parse().map_err(|_| err())?;
        let bytes = v * (1u64 << shift) as f64;
        if !bytes.is_finite() || bytes >= u64::MAX as f64 {
            return Err(err());
        }
        Ok(bytes as u64)
    } else {
        let v: u64 = num.parse().map_err(|_| err())?;
        v.checked_mul(1u64 << shift).ok_or_else(err)
    }
}
