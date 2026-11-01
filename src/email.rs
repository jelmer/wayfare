//! Email address comparison.

/// Whether `a` and `b` name the same mailbox.
///
/// RFC 5321 leaves the local part case-sensitive, but no provider
/// in practice treats it that way, and extractors often upper-case
/// whole addresses. Surrounding whitespace is ignored too.
/// Provider-specific aliasing (Gmail dots, `+tag`) is not applied.
pub fn same_address(a: &str, b: &str) -> bool {
    a.trim().eq_ignore_ascii_case(b.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_case_and_surrounding_space() {
        assert!(same_address(
            "TRAVELLER@EXAMPLE.COM",
            " traveller@example.com"
        ));
    }

    #[test]
    fn different_addresses_differ() {
        assert!(!same_address(
            "traveller@example.com",
            "traveller@example.com.example.net"
        ));
        assert!(!same_address(
            "a.traveller@example.com",
            "atraveller@example.com"
        ));
    }
}
