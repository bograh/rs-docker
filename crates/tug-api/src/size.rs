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

/// [`parse_memory`] for a log size limit, where `0` means no limit: a size that is not
/// written as zero but rounds down to it is an error.
pub fn parse_log_size(s: &str) -> Result<u64, String> {
    let bytes = parse_memory(s)?;
    let number = s.trim().chars().take_while(|c| c.is_ascii_digit() || *c == '.');
    if bytes == 0 && number.into_iter().any(|c| matches!(c, '1'..='9')) {
        return Err(format!("invalid size: {s:?} is less than one byte (write 0 for no limit)"));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_size_rejects_what_rounds_to_zero() {
        for zero in ["0", "0b", "0k", "0MB", "0.0g", "000t", " 0 "] {
            assert_eq!(parse_log_size(zero), Ok(0), "{zero:?}");
        }
        for tiny in ["0.5", "0.00001k", "0.9b", ".0000001m"] {
            let e = parse_log_size(tiny).unwrap_err();
            assert!(e.contains("less than one byte"), "{e}");
        }
        assert_eq!(parse_log_size("0.5k"), Ok(512));
        assert!(parse_log_size("lots").is_err());
    }
}
