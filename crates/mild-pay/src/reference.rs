//! Human-friendly, URL-safe payment references such as `PAY-20261121-7F3K8Q`.
//!
//! Layout: `PAY-` + UTC date `YYYYMMDD` + `-` + 6 random characters from the
//! Crockford base32 alphabet (`0-9` and `A-Z` without `I L O U`), so a
//! reference never contains look-alike characters and needs no URL escaping.
//!
//! The 6-character suffix gives 32^6 ≈ 1.07 billion values per day. That makes
//! collisions rare, but not impossible. `pay_payments.reference` has a UNIQUE
//! constraint, so when an insert hits a unique violation, generate a new
//! reference and retry.
//!
//! ```
//! let r = mild_pay::reference::generate();
//! assert!(mild_pay::reference::is_valid(&r));
//! assert_eq!(r.len(), mild_pay::reference::LEN);
//! ```

use chrono::{NaiveDate, Utc};

/// Prefix of every payment reference.
pub const PREFIX: &str = "PAY";
/// Number of random characters at the end.
pub const SUFFIX_LEN: usize = 6;
/// Total length: `PAY-YYYYMMDD-XXXXXX`.
pub const LEN: usize = PREFIX.len() + 1 + 8 + 1 + SUFFIX_LEN;

/// Crockford base32: 32 symbols, so 5 random bits map to one symbol without bias.
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// New reference dated today (UTC).
pub fn generate() -> String {
    generate_on(Utc::now().date_naive())
}

/// New reference with the given date.
pub fn generate_on(date: NaiveDate) -> String {
    let mut bytes = [0u8; 4];
    getrandom::fill(&mut bytes).expect("operating system random source is unavailable");
    format_reference(date, u32::from_le_bytes(bytes))
}

fn format_reference(date: NaiveDate, mut bits: u32) -> String {
    let mut out = String::with_capacity(LEN);
    out.push_str(PREFIX);
    out.push('-');
    out.push_str(&date.format("%Y%m%d").to_string());
    out.push('-');
    for _ in 0..SUFFIX_LEN {
        out.push(ALPHABET[(bits & 0b1_1111) as usize] as char);
        bits >>= 5;
    }
    out
}

/// True when `s` has the exact reference layout with a real calendar date.
pub fn is_valid(s: &str) -> bool {
    let Some(rest) = s.strip_prefix(PREFIX).and_then(|r| r.strip_prefix('-')) else {
        return false;
    };
    let Some((date, suffix)) = rest.split_once('-') else {
        return false;
    };
    date.len() == 8
        && date.bytes().all(|b| b.is_ascii_digit())
        && NaiveDate::parse_from_str(date, "%Y%m%d").is_ok()
        && suffix.len() == SUFFIX_LEN
        && suffix.bytes().all(|b| ALPHABET.contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::collections::HashSet;

    #[test]
    fn known_layout() {
        let date = NaiveDate::from_ymd_opt(2026, 11, 21).unwrap();
        assert_eq!(format_reference(date, 0), "PAY-20261121-000000");
        assert_eq!(format_reference(date, u32::MAX), "PAY-20261121-ZZZZZZ");
        assert!(is_valid("PAY-20261121-7F3K8Q"));
    }

    #[test]
    fn rejects_malformed() {
        for bad in [
            "",
            "PAY-20261121-7F3K8",   // short suffix
            "PAY-20261121-7F3K8QQ", // long suffix
            "PAY-20261121-7F3K8O",  // O is not in the alphabet
            "PAY-20261121-7f3k8q",  // lowercase
            "PAY-20261321-7F3K8Q",  // month 13
            "PAY-2026112-17F3K8Q",  // wrong separator position
            "INV-20261121-7F3K8Q",
            "PAY_20261121_7F3K8Q",
        ] {
            assert!(!is_valid(bad), "{bad:?} should be invalid");
        }
    }

    #[test]
    fn generated_references_are_distinct() {
        let n = 10_000;
        let refs: HashSet<String> = (0..n).map(|_| generate()).collect();
        // 10k draws from ~1.07e9 values: P(any collision) ≈ 5%; allow a couple.
        assert!(refs.len() >= n - 2, "only {} distinct of {n}", refs.len());
    }

    proptest! {
        #[test]
        fn any_date_and_bits_are_valid_and_url_safe(
            days in 0i32..(9999 - 1000) * 365,
            bits in any::<u32>(),
        ) {
            let date = NaiveDate::from_ymd_opt(1000, 1, 1).unwrap() + chrono::Days::new(days as u64);
            let r = format_reference(date, bits);
            prop_assert_eq!(r.len(), LEN);
            prop_assert!(is_valid(&r), "{}", r);
            prop_assert!(r.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-'));
            let expected_prefix = format!("PAY-{}-", date.format("%Y%m%d"));
            prop_assert!(r.starts_with(&expected_prefix));
        }
    }
}
