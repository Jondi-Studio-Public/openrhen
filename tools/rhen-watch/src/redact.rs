//! What is taken out of a window title or screen text before it is written: web address queries, fragments and
//! sign-in parts, private keys, access tokens, labelled passwords, one-time codes and card numbers.
//!
//! This is pattern matching on text, some of it read from pixels. It lowers the chance of a secret reaching the
//! database; it cannot promise none does.

use std::sync::OnceLock;

use regex::{Captures, Regex};

const GONE: &str = "[redacted]";

struct Rules {
    private_key: Regex,
    url: Regex,
    bare_url: Regex,
    token: Regex,
    bearer: Regex,
    env: Regex,
    labelled: Regex,
    one_time: Regex,
    digits: Regex,
    hex: Regex,
    long: Regex,
}

fn rules() -> &'static Rules {
    static RULES: OnceLock<Rules> = OnceLock::new();
    RULES.get_or_init(|| {
        let r = |p: &str| Regex::new(p).expect("a built-in redaction pattern");
        Rules {
            private_key: r(r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY-----.*?(?:-----END [A-Z ]*PRIVATE KEY-----|\z)"),
            // scheme://[user@]host/path, then a query or fragment.
            url: r(r#"(?i)\b([a-z][a-z0-9+.-]*://)(?:[^\s/?#"'<>]*@)?([^\s?#"'<>]*)(?:[?#][^\s"'<>]*)?"#),
            // An address bar often drops the scheme: host/path?query or /path#key=value.
            bare_url: r(r#"((?:\b(?:[A-Za-z0-9-]+\.)+[A-Za-z]{2,}(?::\d+)?|/)[^\s?#"'<>]*)[?#][^\s"'<>]*=[^\s"'<>]*"#),
            token: r(concat!(
                r"\b(?:sk-[A-Za-z0-9_-]{16,}|(?:sk|pk|rk)_(?:live|test)_[A-Za-z0-9]{10,}|gh[pousr]_[A-Za-z0-9]{20,}",
                r"|github_pat_[A-Za-z0-9_]{20,}|glpat-[A-Za-z0-9_-]{16,}|xox[abprs]-[A-Za-z0-9-]{10,}|AKIA[0-9A-Z]{16}",
                r"|AIza[A-Za-z0-9_-]{30,}|ops_[A-Za-z0-9+/=_-]{30,}|eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{4,})",
            )),
            bearer: r(r"(?i)\b(bearer\s+)[A-Za-z0-9._~+/=-]{12,}"),
            // NAME_TOKEN=value, as shells and .env files write it.
            env: r(r"\b([A-Z0-9_]*(?:KEY|TOKEN|SECRET|PASSWORD|PASSWD)[A-Z0-9_]*\s*=\s*)\S+"),
            labelled: r(concat!(
                r"(?i)\b((?:password|passwd|passphrase|pwd|secret|api[_ -]?key|access[_ -]?key|token|private[_ -]?key",
                r#"|recovery[_ -]code|cvv|cvc|pin)["']?\s*[:=]\s*["']?)[^\s"',;]+"#,
            )),
            one_time: r(concat!(
                r"(?i)\b((?:verification|security|login|sign[- ]?in|one[- ]?time|authentication|auth)\s+code",
                r"|code\s+is|otp)([^0-9\n]{0,20})\d{4,8}\b",
            )),
            digits: r(r"\b\d(?:[ -]?\d){12,18}\b"),
            hex: r(r"\b[0-9a-fA-F]{32,}\b"),
            long: r(r"[A-Za-z0-9_+=-]{24,}"),
        }
    })
}

/// The check every payment card number passes; it keeps order numbers and timestamps readable.
fn luhn(digits: &str) -> bool {
    let sum: u32 = digits
        .chars()
        .filter_map(|c| c.to_digit(10))
        .rev()
        .enumerate()
        .map(|(i, d)| if i % 2 == 1 { if d > 4 { d * 2 - 9 } else { d * 2 } } else { d })
        .sum();
    sum.is_multiple_of(10)
}

/// A long run mixing capitals, small letters and digits is far more likely a key than a word or a file name.
fn looks_random(s: &str) -> bool {
    s.chars().any(|c| c.is_ascii_uppercase())
        && s.chars().any(|c| c.is_ascii_lowercase())
        && s.chars().filter(char::is_ascii_digit).count() >= 3
}

pub fn redact(text: &str) -> String {
    let r = rules();
    let mut s = r.private_key.replace_all(text, "[redacted private key]").into_owned();
    s = r.url.replace_all(&s, "${1}${2}").into_owned();
    s = r.bare_url.replace_all(&s, "${1}").into_owned();
    s = r.token.replace_all(&s, GONE).into_owned();
    s = r.bearer.replace_all(&s, "${1}[redacted]").into_owned();
    s = r.env.replace_all(&s, "${1}[redacted]").into_owned();
    s = r.labelled.replace_all(&s, "${1}[redacted]").into_owned();
    s = r.one_time.replace_all(&s, "${1}${2}[redacted]").into_owned();
    s = r
        .digits
        .replace_all(&s, |c: &Captures| {
            if luhn(&c[0]) {
                "[redacted card]".to_string()
            } else {
                c[0].to_string()
            }
        })
        .into_owned();
    s = r.hex.replace_all(&s, GONE).into_owned();
    r.long
        .replace_all(
            &s,
            |c: &Captures| if looks_random(&c[0]) { GONE.to_string() } else { c[0].to_string() },
        )
        .into_owned()
}
