use super::format_size;

#[test]
fn format_size_uses_binary_units_and_keeps_bytes_exact() {
    assert_eq!(format_size(0), "0 B");
    assert_eq!(format_size(1023), "1023 B");
    assert_eq!(format_size(1024), "1.0 KB");
    assert_eq!(format_size(1536), "1.5 KB");
    assert_eq!(format_size(1024 * 1024), "1.0 MB");
    assert_eq!(format_size(3 * 1024 * 1024 * 1024), "3.0 GB");
    // The unit table stops at PB, so the largest u64 saturates there instead
    // of inventing an unit.
    assert_eq!(format_size(u64::MAX), "16384.0 PB");
}

#[test]
fn a_size_that_would_round_to_1024_takes_the_next_unit() {
    assert_eq!(format_size(1024 * 1024 - 1), "1.0 MB");
    assert_eq!(format_size(1024u64.pow(4) - 1), "1.0 TB");
    // The last count that still rounds down, and the first that does not.
    assert_eq!(format_size(1_048_524), "1023.9 KB");
    assert_eq!(format_size(1_048_525), "1.0 MB");
}
