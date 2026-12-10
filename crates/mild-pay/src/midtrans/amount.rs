//! Exact parsing of Midtrans `gross_amount` into whole Rupiah.

/// Why a `gross_amount` was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AmountError {
    /// Not of the form `123` / `123.00`: signs, spaces, exponents, commas, etc.
    Malformed,
    /// Has a non-zero fractional part, e.g. `150000.50` (Rupiah has no sen).
    Fractional,
    /// Zero: a payment is always > 0.
    Zero,
    /// Larger than a BIGINT can hold.
    TooLarge,
}

impl std::fmt::Display for AmountError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Malformed => "gross_amount is not a plain decimal number",
            Self::Fractional => "gross_amount is not a whole Rupiah amount",
            Self::Zero => "gross_amount must be greater than zero",
            Self::TooLarge => "gross_amount is too large",
        })
    }
}

impl std::error::Error for AmountError {}

/// Parses `"150000.00"` into `150000` without going through floating point.
///
/// Accepts ASCII digits with an optional `.` followed by one or more zeros.
/// Rejects everything else: a non-zero fraction, `-`/`+`, whitespace,
/// exponents, thousands separators, leading zeros (`"0150000.00"`), `"150000."`,
/// `".00"`, zero, and values above `i64::MAX`.
pub fn parse_gross_amount(s: &str) -> Result<i64, AmountError> {
    let (int, frac) = match s.split_once('.') {
        Some((int, frac)) => (int, Some(frac)),
        None => (s, None),
    };
    if int.is_empty() || !int.bytes().all(|b| b.is_ascii_digit()) {
        return Err(AmountError::Malformed);
    }
    if int.len() > 1 && int.starts_with('0') {
        return Err(AmountError::Malformed);
    }
    if let Some(frac) = frac {
        if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
            return Err(AmountError::Malformed);
        }
        if frac.bytes().any(|b| b != b'0') {
            return Err(AmountError::Fractional);
        }
    }
    let value: i64 = int.parse().map_err(|_| AmountError::TooLarge)?;
    if value == 0 {
        return Err(AmountError::Zero);
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::AmountError::*;
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn table() {
        let cases: &[(&str, Result<i64, AmountError>)] = &[
            ("150000.00", Ok(150_000)),
            ("150000", Ok(150_000)),
            ("150000.0", Ok(150_000)),
            ("1.00", Ok(1)),
            ("9223372036854775807.00", Ok(i64::MAX)),
            ("9223372036854775808.00", Err(TooLarge)),
            ("150000.50", Err(Fractional)),
            ("150000.01", Err(Fractional)),
            ("150000.001", Err(Fractional)),
            ("0.00", Err(Zero)),
            ("0", Err(Zero)),
            ("0.50", Err(Fractional)),
            ("", Err(Malformed)),
            (".00", Err(Malformed)),
            ("150000.", Err(Malformed)),
            ("-150000.00", Err(Malformed)),
            ("+150000.00", Err(Malformed)),
            (" 150000.00", Err(Malformed)),
            ("150000.00 ", Err(Malformed)),
            ("150,000.00", Err(Malformed)),
            ("150.000,00", Err(Malformed)),
            ("1.5e5", Err(Malformed)),
            ("1e5", Err(Malformed)),
            ("0150000.00", Err(Malformed)),
            ("150000.00.00", Err(Malformed)),
            ("NaN", Err(Malformed)),
            ("١٥٠٠٠٠", Err(Malformed)), // non-ASCII digits
        ];
        for (input, expected) in cases {
            assert_eq!(&parse_gross_amount(input), expected, "{input:?}");
        }
    }

    proptest! {
        #[test]
        fn whole_amounts_round_trip(n in 1..=i64::MAX, zeros in 0usize..4) {
            let s = if zeros == 0 { n.to_string() } else { format!("{n}.{}", "0".repeat(zeros)) };
            prop_assert_eq!(parse_gross_amount(&s), Ok(n));
        }

        #[test]
        fn any_nonzero_fraction_is_rejected(n in 0..=i64::MAX, frac in 1u32..100) {
            let s = format!("{n}.{frac:02}");
            prop_assert_eq!(parse_gross_amount(&s), Err(Fractional));
        }

        #[test]
        fn never_panics(s in ".*") {
            let _ = parse_gross_amount(&s);
        }
    }
}
