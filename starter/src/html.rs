//! Plain HTML helpers: escaping, money, time, and the page layout.
//! No JavaScript anywhere.

use axum::response::Html;
use chrono::{DateTime, Utc};

/// HTML-escapes text for element content and quoted attribute values.
pub fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// `Rp 1.500.000` (Indonesian thousands separator).
pub fn rupiah(amount: i64) -> String {
    let digits = amount.unsigned_abs().to_string();
    let mut grouped = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            grouped.push('.');
        }
        grouped.push(c);
    }
    if amount < 0 {
        format!("−Rp {grouped}")
    } else {
        format!("Rp {grouped}")
    }
}

/// Local (Jakarta) time for display.
pub fn when(t: DateTime<Utc>) -> String {
    t.with_timezone(&chrono_tz::Asia::Jakarta)
        .format("%Y-%m-%d %H:%M:%S WIB")
        .to_string()
}

const STYLE: &str = r#"
body{font:15px/1.45 system-ui,-apple-system,Segoe UI,Roboto,sans-serif;margin:0;background:#f6f7f9;color:#1d2330}
header{background:#1d2330;color:#fff;padding:10px 24px;display:flex;gap:20px;align-items:baseline}
header a{color:#cfd6e4;text-decoration:none} header a:hover{color:#fff} header b{color:#fff;margin-right:12px}
main{max-width:960px;margin:24px auto;padding:0 24px}
h1{font-size:22px;margin:0 0 16px} h2{font-size:17px;margin:24px 0 8px}
.card{background:#fff;border:1px solid #e2e5ea;border-radius:8px;padding:16px 20px;margin-bottom:16px}
table{border-collapse:collapse;width:100%;background:#fff} th,td{padding:6px 10px;border-bottom:1px solid #eceef2;text-align:left;vertical-align:top}
th{font-weight:600;color:#586174;font-size:13px} td.num{text-align:right;font-variant-numeric:tabular-nums}
form.inline{display:inline} label{display:block;margin:8px 0 2px;font-size:13px;color:#586174}
input,select{font:inherit;padding:6px 8px;border:1px solid #c9ced8;border-radius:5px;min-width:220px}
button{font:inherit;padding:7px 14px;border:1px solid #c9ced8;border-radius:5px;background:#fff;cursor:pointer;margin:8px 8px 0 0}
button.primary{background:#2456d3;border-color:#2456d3;color:#fff}
.st{display:inline-block;padding:1px 8px;border-radius:10px;font-size:12px;font-weight:600;background:#e9ecf2}
.st-PAID{background:#d9f2e1;color:#176b36} .st-PENDING{background:#fff2cc;color:#7a5a00}
.st-FAILED,.st-EXPIRED{background:#fde2e1;color:#9b1c1c} .st-REFUNDED{background:#e4e7fb;color:#333c99}
.muted{color:#7a8396;font-size:13px} .err{color:#9b1c1c;font-weight:600} .ok{color:#176b36}
.gateway{max-width:380px;margin:40px auto;background:#fff;border:2px dashed #8a63d2;border-radius:10px;padding:20px 24px;text-align:center}
.gateway h2{font-size:28px;margin:8px 0} .gateway button{width:100%;margin:6px 0}
.totals td{font-variant-numeric:tabular-nums}
"#;

/// A full page with the shop's navigation.
pub fn page(title: &str, body: &str) -> Html<String> {
    page_with_head(title, "", body)
}

/// [`page`] with extra `<head>` content (e.g. a meta refresh).
pub fn page_with_head(title: &str, head: &str, body: &str) -> Html<String> {
    Html(format!(
        r#"<!doctype html>
<html lang=en><head><meta charset=utf-8><meta name=viewport content="width=device-width,initial-scale=1">
<title>{title} · mild-pay starter</title><style>{STYLE}</style>{head}</head>
<body><header><b>mild-pay starter</b><a href="/">Home</a><a href="/checkout">Checkout</a><a href="/cashier">Cashier</a><a href="/refund">Refund</a></header>
<main><h1>{title}</h1>{body}</main></body></html>"#,
        title = esc(title),
    ))
}

/// A status badge.
pub fn badge(status: &str) -> String {
    format!("<span class=\"st st-{0}\">{0}</span>", esc(status))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escaping_and_money() {
        assert_eq!(
            esc(r#"<b a="x">&'</b>"#),
            "&lt;b a=&quot;x&quot;&gt;&amp;&#39;&lt;/b&gt;"
        );
        assert_eq!(rupiah(150_000), "Rp 150.000");
        assert_eq!(rupiah(1_500_000), "Rp 1.500.000");
        assert_eq!(rupiah(999), "Rp 999");
        assert_eq!(rupiah(0), "Rp 0");
        assert_eq!(rupiah(-100_000), "−Rp 100.000");
    }
}
