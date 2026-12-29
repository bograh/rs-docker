//! File names of a container's rotated log. The shim writes only the current segment,
//! `logs/container.log`; rotation renames it to `container.log.<start>`, where `<start>` is the
//! logical offset (bytes of records written since the container was created) of its first byte.

/// Name of the current segment.
pub const CURRENT_NAME: &str = "container.log";

/// Digits in an old segment's start offset (enough for any `u64`).
const START_DIGITS: usize = 20;

/// Name of the old segment whose first byte is at logical offset `start`.
pub fn segment_name(start: u64) -> String {
    format!("{CURRENT_NAME}.{start:0width$}", width = START_DIGITS)
}

/// The start offset in an old segment's name: the exact inverse of [`segment_name`]. `None`
/// for any other name, including the current segment's.
pub fn parse_segment_name(name: &str) -> Option<u64> {
    let digits = name.strip_prefix(CURRENT_NAME)?.strip_prefix('.')?;
    if digits.len() != START_DIGITS || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_zero_padded_and_round_trip() {
        assert_eq!(segment_name(1234), "container.log.00000000000000001234");
        for start in [0, 1, 1234, 1 << 40, u64::MAX] {
            assert_eq!(parse_segment_name(&segment_name(start)), Some(start), "{start}");
        }
    }

    #[test]
    fn rejects_other_names() {
        for name in [
            "",
            "container.log",
            "container.log.",
            "container.log.1234",
            "container.log.0000000000000000123",
            "container.log.000000000000000001234",
            "container.log.0000000000000000123x",
            "container.log.+0000000000000001234",
            "container.log.99999999999999999999",
            "container.log00000000000000001234",
            "other.log.00000000000000001234",
            "container.log.00000000000000001234.gz",
        ] {
            assert_eq!(parse_segment_name(name), None, "{name:?}");
        }
    }
}
