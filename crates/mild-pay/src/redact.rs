//! Scrubbing of text that reaches logs or is stored (error messages from
//! gateways and hooks): no keys, signatures, tokens, or full card / account
//! numbers.
//!
//! [`scrub`] replaces
//! - gateway keys (`SB-Mid-server-…`, `Mid-server-…`, `xnd_development_…`, …)
//!   and `Basic` / `Bearer` credentials;
//! - values of sensitive fields (`signature_key`, `server_key`,
//!   `callback_token`, `card_number`, `va_number`, `account_number`, …) in
//!   JSON or `key=value` text;
//! - hex runs of 40+ characters (signatures, tokens);
//! - card and account numbers: 10+ digits in a row, or 12+ digits in groups
//!   of 4+ (`4811 1111 1111 1114`), keeping only the last 4 digits.
//!
//! Amounts, dates, references such as `PAY-20261121-7F3K8Q`, event ids and
//! UUIDs are left alone.

/// Field names whose value is always hidden (compared case-insensitively).
const SENSITIVE_FIELDS: &[&str] = &[
    "signature_key",
    "server_key",
    "client_key",
    "secret_key",
    "api_key",
    "callback_token",
    "x-callback-token",
    "authorization",
    "password",
    "card_number",
    "card_token",
    "saved_token_id",
    "token_id",
    "cvv",
    "va_number",
    "bill_key",
    "payment_code",
    "account_number",
    "bank_account_number",
];

const KEY_PREFIXES: &[&str] = &[
    "SB-Mid-server-",
    "SB-Mid-client-",
    "Mid-server-",
    "Mid-client-",
    "xnd_development_",
    "xnd_production_",
    "xnd_public_",
];

const MASK: &str = "[redacted]";

/// `text` with secrets and card/account numbers removed; see the module docs.
pub fn scrub(text: &str) -> String {
    let text = hide_fields(text);
    let text = hide_credentials(&text);
    let text = hide_hex(&text);
    hide_numbers(&text)
}

fn token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '+' | '/' | '=' | '~')
}

/// `"field": "value"`, `"field":123`, `field=value` -> value hidden.
fn hide_fields(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    'outer: while i < text.len() {
        for field in SENSITIVE_FIELDS {
            if lower[i..].starts_with(field)
                && (i == 0 || !token_char(bytes[i - 1] as char) || bytes[i - 1] == b'-')
                && !lower[i + field.len()..]
                    .starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
            {
                // field name, optional closing quote, spaces, ':' or '=', spaces
                let mut j = i + field.len();
                if text[j..].starts_with('"') {
                    j += 1;
                }
                while j < text.len() && matches!(bytes[j], b' ' | b'\t') {
                    j += 1;
                }
                if j < text.len() && matches!(bytes[j], b':' | b'=') {
                    j += 1;
                    while j < text.len() && matches!(bytes[j], b' ' | b'\t') {
                        j += 1;
                    }
                    out.push_str(&text[i..j]);
                    if text[j..].starts_with('"') {
                        // quoted value up to the closing quote
                        let end = text[j + 1..]
                            .find('"')
                            .map(|e| j + 1 + e)
                            .unwrap_or(text.len());
                        out.push('"');
                        out.push_str(MASK);
                        i = (end + 1).min(text.len());
                        if end < text.len() {
                            out.push('"');
                        }
                    } else {
                        let end = text[j..]
                            .find(|c: char| {
                                matches!(c, ',' | '}' | ']' | '&' | ';') || c.is_whitespace()
                            })
                            .map(|e| j + e)
                            .unwrap_or(text.len());
                        out.push_str(MASK);
                        i = end;
                    }
                    continue 'outer;
                }
            }
        }
        let c = text[i..].chars().next().expect("in bounds");
        out.push(c);
        i += c.len_utf8();
    }
    out
}

/// Gateway keys by prefix, and `Basic` / `Bearer` credentials.
fn hide_credentials(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    'outer: while i < text.len() {
        let at_boundary = i == 0 || !token_char(text[..i].chars().next_back().unwrap_or(' '));
        if at_boundary {
            for prefix in KEY_PREFIXES {
                if text[i..].starts_with(prefix) {
                    let end = text[i..]
                        .find(|c: char| !token_char(c))
                        .map(|e| i + e)
                        .unwrap_or(text.len());
                    out.push_str(prefix);
                    out.push_str(MASK);
                    i = end;
                    continue 'outer;
                }
            }
            for scheme in ["Basic ", "Bearer ", "basic ", "bearer "] {
                if text[i..].starts_with(scheme) {
                    let start = i + scheme.len();
                    let end = text[start..]
                        .find(|c: char| !token_char(c))
                        .map(|e| start + e)
                        .unwrap_or(text.len());
                    if end > start {
                        out.push_str(scheme);
                        out.push_str(MASK);
                        i = end;
                        continue 'outer;
                    }
                }
            }
        }
        let c = text[i..].chars().next().expect("in bounds");
        out.push(c);
        i += c.len_utf8();
    }
    out
}

/// Hex runs of 40+ characters (signatures, tokens).
fn hide_hex(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i].is_ascii_hexdigit() && (i == 0 || !chars[i - 1].is_ascii_alphanumeric()) {
            let mut j = i;
            while j < chars.len() && chars[j].is_ascii_hexdigit() {
                j += 1;
            }
            let bounded = j == chars.len() || !chars[j].is_ascii_alphanumeric();
            if j - i >= 40 && bounded {
                out.push_str("[redacted-hex]");
                i = j;
                continue;
            }
            out.extend(&chars[i..j]);
            i = j;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Card / account numbers -> all but the last 4 digits masked.
fn hide_numbers(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        let starts_number =
            chars[i].is_ascii_digit() && (i == 0 || !chars[i - 1].is_ascii_alphanumeric());
        if starts_number {
            // digit groups joined by single spaces or dashes
            let mut groups: Vec<(usize, usize)> = Vec::new();
            let mut j = i;
            loop {
                let g = j;
                while j < chars.len() && chars[j].is_ascii_digit() {
                    j += 1;
                }
                groups.push((g, j));
                if j + 1 < chars.len()
                    && matches!(chars[j], ' ' | '-')
                    && chars[j + 1].is_ascii_digit()
                {
                    j += 1;
                } else {
                    break;
                }
            }
            let bounded = j == chars.len() || !chars[j].is_ascii_alphanumeric();
            let digits: usize = groups.iter().map(|(a, b)| b - a).sum();
            let card_like =
                groups.len() > 1 && digits >= 12 && groups.iter().all(|(a, b)| b - a >= 4);
            let end = if bounded && (card_like || (groups.len() == 1 && digits >= 10)) {
                j
            } else {
                // only the first group is considered on its own
                let (a, b) = groups[0];
                let solo_bounded = b == chars.len() || !chars[b].is_ascii_alphanumeric();
                if solo_bounded && b - a >= 10 { b } else { 0 }
            };
            if end > 0 {
                let total: usize = chars[i..end].iter().filter(|c| c.is_ascii_digit()).count();
                let mut seen = 0;
                for &c in &chars[i..end] {
                    if c.is_ascii_digit() {
                        seen += 1;
                        out.push(if seen + 4 > total { c } else { '*' });
                    } else {
                        out.push(c);
                    }
                }
                i = end;
                continue;
            }
            // not a card/account number: copy the first group and go on
            let (_, b) = groups[0];
            out.extend(&chars[i..b]);
            i = b;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_are_removed() {
        let sig = "2fbbcb6dfb73ff544511f1867aa89b253b5f9d0e636745865e421efd0de599704a0f8db82a77357d2bca6389960f065a5144ff0a9013516aff380962a90f04cc";
        let text = format!(
            r#"{{"status_code":"500","signature_key":"{sig}","server_key": "SB-Mid-server-abc123XYZ","note":"key Mid-server-LIVEKEY9 and xnd_production_ZZZ_yy here","authorization":"Basic U0ItTWlkOg==","card_number":"4811111111111114","va_numbers":[{{"bank":"bca","va_number":"12345678901"}}],"x-callback-token":"tok-123"}} Bearer eyJhbGciOi.payload.sig"#
        );
        let s = scrub(&text);
        for secret in [
            sig,
            "abc123XYZ",
            "LIVEKEY9",
            "ZZZ_yy",
            "U0ItTWlkOg==",
            "4811111111111114",
            "12345678901",
            "tok-123",
            "eyJhbGciOi",
        ] {
            assert!(!s.contains(secret), "{secret} left in {s}");
        }
        assert!(s.contains("\"status_code\":\"500\""), "{s}");
        assert!(
            s.contains("key Mid-server-[redacted] and xnd_production_[redacted] here"),
            "{s}"
        );
    }

    #[test]
    fn card_and_account_numbers_keep_the_last_4() {
        assert_eq!(
            scrub("card 4811111111111114 declined"),
            "card ************1114 declined"
        );
        assert_eq!(
            scrub("card 4811 1111 1111 1114."),
            "card **** **** **** 1114."
        );
        assert_eq!(
            scrub("card 4811-1111-1111-1114"),
            "card ****-****-****-1114"
        );
        assert_eq!(scrub("acct=8808123456789"), "acct=*********6789");
        assert_eq!(scrub("phone 081234567890"), "phone ********7890");
        // a serde error echoing the value
        assert_eq!(
            scrub("invalid type: integer `4811111111111114`, expected a string"),
            "invalid type: integer `************1114`, expected a string"
        );
    }

    #[test]
    fn ordinary_text_is_left_alone() {
        for text in [
            "PAY-20261121-7F3K8Q: gateway returned HTTP 503",
            "gross_amount 150000.00 does not match payment amount 100000",
            "2026-11-21 10:00:00 +0700",
            "transaction 9aed5972-5b6a-401e-894b-a32c91ed1a3a not found",
            "event evt_0123456789abcdef0123456789abcdef",
            "order_id 1111, status_code 200",
            "Rp 1 500 000",
            "amount 999999999",
        ] {
            assert_eq!(scrub(text), text);
        }
    }
}
