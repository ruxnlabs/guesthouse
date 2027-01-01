//! Structural JSON secret scrubber for Lens events and strings.
//!
//! Redacts secret-bearing object keys (`KEY`, `SECRET`, `TOKEN`, `PASSWORD`, `AUTH`, `CREDENTIAL`,
//! etc.) and common credential/token patterns inside strings, while strictly preserving numeric
//! `[u64; 3]` `gpu.present` `data.token` arrays and packed `frame.times` deltas.

use serde_json::Value;

pub const REDACTED: &str = "<redacted>";

const SENSITIVE_KEY_SUBSTRINGS: &[&str] =
    &["KEY", "SECRET", "TOKEN", "PASSWORD", "PASSWD", "AUTH", "CREDENTIAL", "BEARER", "COOKIE", "SESSION_ID"];

const INLINE_KV_PREFIXES: &[&str] = &[
    "AUTHORIZATION",
    "PASSWORD",
    "PASSWD",
    "SECRET",
    "TOKEN",
    "API_KEY",
    "APIKEY",
    "AUTH",
    "CREDENTIAL",
    "ACCESS_KEY",
];

const TOKEN_PREFIXES: &[&str] = &[
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "glpat-",
    "sk_live_",
    "sk_test_",
    "sk-",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "AIza",
];

#[derive(Clone, Copy, PartialEq)]
enum Data {
    Other,
    Present,
    Times,
}

/// Preserve only the structured binary fields directly inside the right event's data.
pub fn scrub_event(event: &mut Value) {
    let data = match event.get("kind").and_then(Value::as_str) {
        Some("gpu.present") => Data::Present,
        Some("frame.times") => Data::Times,
        _ => Data::Other,
    };
    if let Value::Object(map) = event {
        for (key, value) in map.iter_mut() {
            if key == "data" {
                scrub_value_inner(value, data);
            } else if is_sensitive_key(key) {
                *value = Value::String(REDACTED.to_owned());
            } else {
                scrub_value_inner(value, Data::Other);
            }
        }
    } else {
        scrub_value_inner(event, Data::Other);
    }
}

/// Recursively scrubs any JSON value without event-specific exemptions.
pub fn scrub_value(value: &mut Value) {
    scrub_value_inner(value, Data::Other);
}

fn scrub_value_inner(value: &mut Value, data: Data) {
    match value {
        Value::Object(map) => {
            for (key, child) in map.iter_mut() {
                if data == Data::Present && key == "token" && is_numeric_present_token(child) {
                    continue;
                }
                // A legal base64 word can include a token prefix, even after '+' or '/'.
                if data == Data::Times
                    && key == "deltas"
                    && child.as_str().and_then(crate::frame_times::unpack_deltas).is_some()
                {
                    continue;
                }
                if is_sensitive_key(key) {
                    *child = Value::String(REDACTED.to_owned());
                } else {
                    scrub_value_inner(child, Data::Other);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                scrub_value_inner(item, Data::Other);
            }
        }
        Value::String(text) => {
            *text = scrub_str(text);
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn is_numeric_present_token(value: &Value) -> bool {
    matches!(value, Value::Array(items) if items.len() == 3 && items.iter().all(Value::is_u64))
}

fn is_sensitive_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    SENSITIVE_KEY_SUBSTRINGS.iter().any(|needle| upper.contains(needle))
}

/// Scrubs credentials, private keys, auth headers, URL userinfo, inline `KEY=val`, and known tokens.
pub fn scrub_str(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }
    if input.contains("-----BEGIN ") && input.contains("PRIVATE KEY-----") {
        return scrub_pem_blocks(input);
    }
    let step1 = scrub_url_credentials(input);
    let step2 = scrub_auth_schemes(&step1);
    let step3 = scrub_inline_kv(&step2);
    scrub_token_literals(&step3)
}

fn scrub_pem_blocks(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(begin) = rest.find("-----BEGIN ") {
        let after_begin = &rest[begin..];
        if let Some(header_end) = after_begin.find("PRIVATE KEY-----") {
            out.push_str(&rest[..begin]);
            out.push_str(REDACTED);
            let search_from = header_end + "PRIVATE KEY-----".len();
            if let Some(end_rel) = after_begin[search_from..].find("-----END ")
                && let Some(tail_rel) = after_begin[search_from + end_rel..].find("-----")
            {
                let after_first_dashes = search_from + end_rel + "-----END ".len();
                if let Some(close_rel) = after_begin[after_first_dashes..].find("-----") {
                    rest = &after_begin[after_first_dashes + close_rel + "-----".len()..];
                    let _ = tail_rel;
                    continue;
                }
            }
            rest = "";
            break;
        } else {
            out.push_str(&rest[..begin + "-----BEGIN ".len()]);
            rest = &rest[begin + "-----BEGIN ".len()..];
        }
    }
    out.push_str(rest);
    let step1 = scrub_url_credentials(&out);
    let step2 = scrub_auth_schemes(&step1);
    let step3 = scrub_inline_kv(&step2);
    scrub_token_literals(&step3)
}

fn scrub_url_credentials(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find("://") {
        let prefix_end = pos + 3;
        out.push_str(&rest[..prefix_end]);
        let after = &rest[prefix_end..];
        let auth_end = after.find(['/', ' ', '\t', '\r', '\n', '"', '\'']).unwrap_or(after.len());
        let authority = &after[..auth_end];
        if let Some(at) = authority.rfind('@') {
            out.push_str(REDACTED);
            out.push('@');
            out.push_str(&authority[at + 1..]);
            rest = &after[auth_end..];
        } else {
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

fn scrub_auth_schemes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let matched = ["Bearer ", "Basic "].iter().find_map(|scheme| {
            let len = scheme.len();
            if i + len <= bytes.len() && bytes[i..i + len].eq_ignore_ascii_case(scheme.as_bytes()) {
                let boundary_ok = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
                boundary_ok.then_some(len)
            } else {
                None
            }
        });
        if let Some(scheme_len) = matched {
            out.push_str(&input[i..i + scheme_len]);
            i += scheme_len;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                out.push(bytes[i] as char);
                i += 1;
            }
            let start = i;
            while i < bytes.len() && !is_token_delim(bytes[i]) {
                i += 1;
            }
            if i > start {
                out.push_str(REDACTED);
            }
        } else {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn scrub_inline_kv(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let key_match = INLINE_KV_PREFIXES.iter().find_map(|kw| {
            let len = kw.len();
            if i + len < bytes.len() && bytes[i..i + len].eq_ignore_ascii_case(kw.as_bytes()) {
                let before_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
                let sep = bytes[i + len];
                // `Token::next` is the name of a function and says no secret.
                let is_scope = sep == b':' && bytes.get(i + len + 1) == Some(&b':');
                (before_ok && !is_scope && (sep == b'=' || sep == b':')).then_some((*kw, len, sep))
            } else {
                None
            }
        });
        if let Some((kw, kw_len, sep)) = key_match {
            out.push_str(&input[i..i + kw_len + 1]);
            i += kw_len + 1;
            while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
                out.push(bytes[i] as char);
                i += 1;
            }
            let quoted = i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'');
            let quote = if quoted { bytes[i] } else { 0 };
            if quoted {
                out.push(quote as char);
                i += 1;
            }
            let start = i;
            while i < bytes.len() {
                if quoted {
                    if bytes[i] == quote {
                        break;
                    }
                } else if is_token_delim(bytes[i]) {
                    break;
                }
                i += 1;
            }
            // HTTP `Authorization: <Scheme> <credential>` headers place the secret in the second
            // whitespace-separated token after the scheme name (e.g. `Token`, `ApiKey`, `Bearer`).
            if !quoted && kw == "AUTHORIZATION" && sep == b':' && i > start {
                let mut probe = i;
                while probe < bytes.len() && matches!(bytes[probe], b' ' | b'\t') {
                    probe += 1;
                }
                let cred_start = probe;
                while probe < bytes.len() && !is_token_delim(bytes[probe]) {
                    probe += 1;
                }
                if probe > cred_start
                    && bytes[cred_start] != b'-'
                    && !bytes[cred_start..probe].iter().any(|&b| b == b'=' || b == b':')
                {
                    i = probe;
                }
            }
            if i > start {
                out.push_str(REDACTED);
            }
            if quoted && i < bytes.len() && bytes[i] == quote {
                out.push(quote as char);
                i += 1;
            }
        } else {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn scrub_token_literals(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let boundary_ok = i == 0 || !is_word_char(bytes[i - 1]);
        if boundary_ok {
            if let Some(end) = match_prefixed_token(input, i) {
                out.push_str(REDACTED);
                i = end;
                continue;
            }
            if let Some(end) = match_aws_key(bytes, i) {
                out.push_str(REDACTED);
                i = end;
                continue;
            }
            if let Some(end) = match_jwt(bytes, i) {
                out.push_str(REDACTED);
                i = end;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn match_prefixed_token(input: &str, start: usize) -> Option<usize> {
    let bytes = input.as_bytes();
    for prefix in TOKEN_PREFIXES {
        if bytes[start..].starts_with(prefix.as_bytes()) {
            let mut end = start + prefix.len();
            while end < bytes.len() && is_token_body(bytes[end]) {
                end += 1;
            }
            if end - (start + prefix.len()) >= 8 {
                return Some(end);
            }
        }
    }
    None
}

fn match_aws_key(bytes: &[u8], start: usize) -> Option<usize> {
    if start + 20 > bytes.len() {
        return None;
    }
    if &bytes[start..start + 4] != b"AKIA" {
        return None;
    }
    if !bytes[start + 4..start + 20].iter().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()) {
        return None;
    }
    if start + 20 < bytes.len() && is_word_char(bytes[start + 20]) {
        return None;
    }
    Some(start + 20)
}

fn match_jwt(bytes: &[u8], start: usize) -> Option<usize> {
    if start + 12 > bytes.len() || &bytes[start..start + 3] != b"eyJ" {
        return None;
    }
    let mut end = start;
    while end < bytes.len() && (is_token_body(bytes[end]) || bytes[end] == b'.') {
        end += 1;
    }
    let segs: Vec<&[u8]> = bytes[start..end].split(|&b| b == b'.').collect();
    if segs.len() == 3 && segs[0].len() >= 8 && segs[1].len() >= 8 && segs[2].len() >= 8 {
        Some(end)
    } else {
        None
    }
}

fn is_token_delim(b: u8) -> bool {
    b.is_ascii_whitespace() || matches!(b, b'"' | b'\'' | b',' | b';' | b'&' | b')' | b']' | b'}')
}

fn is_word_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_token_body(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
}

#[cfg(test)]
#[path = "scrub_tests.rs"]
mod tests;
