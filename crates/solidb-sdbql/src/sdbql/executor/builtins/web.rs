//! Web-development built-in functions for SDBQL.
//!
//! Security & Auth:
//! - ESCAPE_HTML, UNESCAPE_HTML
//! - BASE64URL_ENCODE, BASE64URL_DECODE
//! - IS_SAFE_URL
//! - JWT_DECODE
//! - CONSTANT_TIME_EQ
//!
//! Emails, URLs & Domains:
//! - NORMALIZE_EMAIL, NORMALIZE_URL
//! - REGISTERABLE_DOMAIN, URL_JOIN
//!
//! Validation & Lenient Parsing:
//! - IS_JSON, TRY_PARSE_JSON
//! - IS_DOMAIN, IS_SLUG, IS_HEX_COLOR
//!
//! UI, CMS & Privacy:
//! - STRIP_MARKDOWN, READING_TIME
//! - INITIALS
//! - MASK_EMAIL, MASK_PHONE
//! - PLURALIZE

use crate::error::{DbError, DbResult};
use base64::{
    engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD},
    Engine as _,
};
use once_cell::sync::Lazy;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use url::Url;

pub const NAMES: &[&str] = &[
    "ESCAPE_HTML",
    "UNESCAPE_HTML",
    "BASE64URL_ENCODE",
    "BASE64URL_DECODE",
    "IS_SAFE_URL",
    "JWT_DECODE",
    "CONSTANT_TIME_EQ",
    "NORMALIZE_EMAIL",
    "NORMALIZE_URL",
    "REGISTERABLE_DOMAIN",
    "URL_JOIN",
    "IS_JSON",
    "TRY_PARSE_JSON",
    "IS_DOMAIN",
    "IS_SLUG",
    "IS_HEX_COLOR",
    "STRIP_MARKDOWN",
    "READING_TIME",
    "INITIALS",
    "MASK_EMAIL",
    "MASK_PHONE",
    "PLURALIZE",
];

static TRACKING_PARAMS: Lazy<HashSet<&'static str>> = Lazy::new(|| {
    HashSet::from([
        "fbclid", "gclid", "dclid", "msclkid", "mc_cid", "mc_eid", "ref_src", "igshid", "yclid",
    ])
});

static MULTI_PART_TLDS: Lazy<HashSet<&'static str>> = Lazy::new(|| {
    HashSet::from([
        "co.uk",
        "org.uk",
        "gov.uk",
        "ac.uk",
        "net.uk",
        "com.au",
        "net.au",
        "org.au",
        "edu.au",
        "gov.au",
        "co.jp",
        "ne.jp",
        "or.jp",
        "ac.jp",
        "go.jp",
        "com.br",
        "net.br",
        "org.br",
        "co.nz",
        "net.nz",
        "org.nz",
        "co.in",
        "net.in",
        "org.in",
        "com.mx",
        "co.za",
        "com.cn",
        "net.cn",
        "org.cn",
        "co.kr",
        "com.tw",
        "com.sg",
        "com.hk",
        "co.il",
        "com.tr",
        "com.ar",
        "eu.org",
        "asso.fr",
        "nom.fr",
        "gouv.fr",
        "github.io",
        "gitlab.io",
        "vercel.app",
        "netlify.app",
        "pages.dev",
        "onrender.com",
        "herokuapp.com",
        "cloudfront.net",
        "s3.amazonaws.com",
    ])
});

static PLUS_TAG_PROVIDERS: Lazy<HashSet<&'static str>> = Lazy::new(|| {
    HashSet::from([
        "gmail.com",
        "googlemail.com",
        "outlook.com",
        "hotmail.com",
        "live.com",
        "msn.com",
        "icloud.com",
        "me.com",
        "mac.com",
        "proton.me",
        "protonmail.com",
        "fastmail.com",
        "zoho.com",
    ])
});

fn arity(name: &str, expected: &str) -> DbError {
    DbError::ExecutionError(format!("{name}: expects {expected} argument(s)"))
}

pub fn evaluate(name: &str, args: &[Value]) -> DbResult<Option<Value>> {
    let val = match name {
        "ESCAPE_HTML" => escape_html(name, args)?,
        "UNESCAPE_HTML" => unescape_html(name, args)?,
        "BASE64URL_ENCODE" => base64url_encode(name, args)?,
        "BASE64URL_DECODE" => base64url_decode(name, args)?,
        "IS_SAFE_URL" => is_safe_url(name, args)?,
        "JWT_DECODE" => jwt_decode(name, args)?,
        "CONSTANT_TIME_EQ" => constant_time_eq(name, args)?,
        "NORMALIZE_EMAIL" => normalize_email(name, args)?,
        "NORMALIZE_URL" => normalize_url(name, args)?,
        "REGISTERABLE_DOMAIN" => registerable_domain(name, args)?,
        "URL_JOIN" => url_join(name, args)?,
        "IS_JSON" => is_json(name, args)?,
        "TRY_PARSE_JSON" => try_parse_json(name, args)?,
        "IS_DOMAIN" => is_domain(name, args)?,
        "IS_SLUG" => is_slug(name, args)?,
        "IS_HEX_COLOR" => is_hex_color(name, args)?,
        "STRIP_MARKDOWN" => strip_markdown(name, args)?,
        "READING_TIME" => reading_time(name, args)?,
        "INITIALS" => initials(name, args)?,
        "MASK_EMAIL" => mask_email(name, args)?,
        "MASK_PHONE" => mask_phone(name, args)?,
        "PLURALIZE" => pluralize(name, args)?,
        _ => return Ok(None),
    };
    Ok(Some(val))
}

fn require_str<'a>(name: &str, v: &'a Value) -> DbResult<&'a str> {
    v.as_str()
        .ok_or_else(|| DbError::ExecutionError(format!("{name}: argument must be a string")))
}

fn escape_html(name: &str, args: &[Value]) -> DbResult<Value> {
    if args.len() != 1 {
        return Err(arity(name, "1"));
    }
    if args[0].is_null() {
        return Ok(Value::Null);
    }
    let s = require_str(name, &args[0])?;
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    Ok(Value::String(out))
}

fn unescape_html(name: &str, args: &[Value]) -> DbResult<Value> {
    if args.len() != 1 {
        return Err(arity(name, "1"));
    }
    if args[0].is_null() {
        return Ok(Value::Null);
    }
    let s = require_str(name, &args[0])?;
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        // Only as far as the longest entity: a search to the end of the text
        // for each `&` made a text full of them quadratic.
        if let Some(semi) = after.bytes().take(13).position(|b| b == b';') {
            let entity = &after[..semi];
            let decoded = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some(' '),
                _ => numeric_entity(entity),
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    Ok(Value::String(out))
}

/// The character of `#65` or `#x41`.
fn numeric_entity(entity: &str) -> Option<char> {
    let number = entity.strip_prefix('#')?;
    let (digits, radix) = match number.strip_prefix(['x', 'X']) {
        Some(hex) => (hex, 16),
        None => (number, 10),
    };
    // `from_str_radix` takes a sign, an entity does not.
    if digits.starts_with('+') {
        return None;
    }
    u32::from_str_radix(digits, radix)
        .ok()
        .and_then(char::from_u32)
}

fn base64url_encode(name: &str, args: &[Value]) -> DbResult<Value> {
    if args.len() != 1 {
        return Err(arity(name, "1"));
    }
    if args[0].is_null() {
        return Ok(Value::Null);
    }
    let s = require_str(name, &args[0])?;
    Ok(Value::String(URL_SAFE_NO_PAD.encode(s.as_bytes())))
}

fn decode_b64url_bytes(s: &str) -> Result<Vec<u8>, base64::DecodeError> {
    let trimmed = s.trim();
    if trimmed.contains('=') {
        URL_SAFE.decode(trimmed)
    } else {
        URL_SAFE_NO_PAD.decode(trimmed)
    }
}

fn base64url_decode(name: &str, args: &[Value]) -> DbResult<Value> {
    if args.len() != 1 {
        return Err(arity(name, "1"));
    }
    if args[0].is_null() {
        return Ok(Value::Null);
    }
    let s = require_str(name, &args[0])?;
    let bytes = decode_b64url_bytes(s)
        .map_err(|e| DbError::ExecutionError(format!("{name}: invalid base64url: {e}")))?;
    let text = String::from_utf8(bytes).map_err(|e| {
        DbError::ExecutionError(format!("{name}: decoded bytes are not UTF-8: {e}"))
    })?;
    Ok(Value::String(text))
}

fn is_safe_url(name: &str, args: &[Value]) -> DbResult<Value> {
    if args.len() != 1 {
        return Err(arity(name, "1"));
    }
    let Some(raw) = args[0].as_str() else {
        return Ok(Value::Bool(false));
    };
    // Strip ASCII whitespace and control characters that browsers ignore in schemes
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control() && !c.is_ascii_whitespace())
        .collect();
    if cleaned.is_empty() {
        return Ok(Value::Bool(false));
    }
    // Protocol-relative or relative URLs (no scheme before '/', '?', '#')
    if cleaned.starts_with('/')
        || cleaned.starts_with('#')
        || cleaned.starts_with('?')
        || cleaned.starts_with("./")
        || cleaned.starts_with("../")
    {
        return Ok(Value::Bool(true));
    }
    let lower = cleaned.to_ascii_lowercase();
    if let Some(colon) = lower.find(':') {
        let before_colon = &lower[..colon];
        if before_colon.contains('/') || before_colon.contains('?') || before_colon.contains('#') {
            return Ok(Value::Bool(true));
        }
        let safe = matches!(before_colon, "http" | "https" | "mailto" | "tel");
        return Ok(Value::Bool(safe));
    }
    Ok(Value::Bool(true))
}

fn jwt_decode(name: &str, args: &[Value]) -> DbResult<Value> {
    if args.len() != 1 {
        return Err(arity(name, "1"));
    }
    if args[0].is_null() {
        return Ok(Value::Null);
    }
    let token = require_str(name, &args[0])?.trim();
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 2 && parts.len() != 3 {
        return Err(DbError::ExecutionError(format!(
            "{name}: invalid JWT format (expected 2 or 3 dot-separated parts)"
        )));
    }
    let header_bytes = decode_b64url_bytes(parts[0]).map_err(|e| {
        DbError::ExecutionError(format!("{name}: invalid JWT header encoding: {e}"))
    })?;
    let payload_bytes = decode_b64url_bytes(parts[1]).map_err(|e| {
        DbError::ExecutionError(format!("{name}: invalid JWT payload encoding: {e}"))
    })?;

    let header: Value = serde_json::from_slice(&header_bytes)
        .map_err(|e| DbError::ExecutionError(format!("{name}: invalid JWT header JSON: {e}")))?;
    let payload: Value = serde_json::from_slice(&payload_bytes)
        .map_err(|e| DbError::ExecutionError(format!("{name}: invalid JWT payload JSON: {e}")))?;

    let mut out = Map::new();
    out.insert("header".to_string(), header);
    out.insert("payload".to_string(), payload);
    out.insert(
        "signature".to_string(),
        Value::String(parts.get(2).copied().unwrap_or("").to_string()),
    );
    Ok(Value::Object(out))
}

fn constant_time_eq(name: &str, args: &[Value]) -> DbResult<Value> {
    if args.len() != 2 {
        return Err(arity(name, "2"));
    }
    let (Some(a), Some(b)) = (args[0].as_str(), args[1].as_str()) else {
        return Ok(Value::Bool(false));
    };
    Ok(Value::Bool(solidb_types::crypto::constant_time_eq(
        a.as_bytes(),
        b.as_bytes(),
    )))
}

fn normalize_email(name: &str, args: &[Value]) -> DbResult<Value> {
    if args.len() != 1 {
        return Err(arity(name, "1"));
    }
    if args[0].is_null() {
        return Ok(Value::Null);
    }
    let raw = require_str(name, &args[0])?.trim();
    let Some((local_raw, domain_raw)) = raw.split_once('@') else {
        return Ok(Value::Null);
    };
    if local_raw.is_empty() || domain_raw.is_empty() || domain_raw.contains('@') {
        return Ok(Value::Null);
    }
    let mut domain = domain_raw.to_ascii_lowercase();
    let mut local = local_raw.to_ascii_lowercase();

    if domain == "googlemail.com" {
        domain = "gmail.com".to_string();
    }
    if PLUS_TAG_PROVIDERS.contains(domain.as_str()) {
        if let Some((base, _)) = local.split_once('+') {
            local = base.to_string();
        }
    }
    if domain == "gmail.com" {
        local = local.replace('.', "");
    }
    if local.is_empty() {
        return Ok(Value::Null);
    }
    Ok(Value::String(format!("{local}@{domain}")))
}

fn normalize_url(name: &str, args: &[Value]) -> DbResult<Value> {
    if args.len() != 1 {
        return Err(arity(name, "1"));
    }
    if args[0].is_null() {
        return Ok(Value::Null);
    }
    let raw = require_str(name, &args[0])?.trim();
    let Ok(mut url) = Url::parse(raw) else {
        return Ok(Value::Null);
    };
    url.set_fragment(None);

    // The parameters are kept as written: decoding and encoding them again
    // turned `?flag` into `?flag=`. The sort is stable and by name alone:
    // the order of a repeated parameter is part of what it says.
    let mut params: Vec<(String, &str)> = url
        .query()
        .unwrap_or("")
        .split('&')
        .filter(|param| !param.is_empty())
        .map(|param| {
            let name = url::form_urlencoded::parse(param.as_bytes())
                .next()
                .map(|(name, _)| name.into_owned())
                .unwrap_or_default();
            (name, param)
        })
        .filter(|(name, _)| {
            let name = name.to_ascii_lowercase();
            !name.starts_with("utm_") && !TRACKING_PARAMS.contains(name.as_str())
        })
        .collect();
    params.sort_by(|a, b| a.0.cmp(&b.0));
    let query = params
        .iter()
        .map(|(_, param)| *param)
        .collect::<Vec<_>>()
        .join("&");
    url.set_query((!query.is_empty()).then_some(query.as_str()));

    // Remove trailing slash for non-root paths
    let path = url.path().to_string();
    if path.len() > 1 && path.ends_with('/') {
        let trimmed = path.trim_end_matches('/');
        url.set_path(if trimmed.is_empty() { "/" } else { trimmed });
    }

    Ok(Value::String(url.to_string()))
}

fn registerable_domain(name: &str, args: &[Value]) -> DbResult<Value> {
    if args.len() != 1 {
        return Err(arity(name, "1"));
    }
    if args[0].is_null() {
        return Ok(Value::Null);
    }
    let raw = require_str(name, &args[0])?.trim();
    if raw.is_empty() {
        return Ok(Value::Null);
    }
    // A bare host goes through the same parser as a URL, which takes the
    // user, the port and the path off, and refuses what is not a host.
    let has_scheme = raw
        .split_once("://")
        .is_some_and(|(scheme, _)| !scheme.contains(['/', '?', '#']));
    let parsed = if has_scheme {
        Url::parse(raw)
    } else if raw.starts_with('/') && !raw.starts_with("//") {
        return Ok(Value::Null); // a path
    } else {
        Url::parse(&format!("http://{}", raw.trim_start_matches('/')))
    };
    let Some(host) = parsed
        .ok()
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
    else {
        return Ok(Value::Null);
    };
    // `example.com.` is `example.com`, written from the root.
    let host = host.strip_suffix('.').unwrap_or(&host);
    if host.starts_with('[') || host.parse::<std::net::IpAddr>().is_ok() {
        return Ok(Value::Null);
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels.iter().any(|l| l.is_empty()) {
        return Ok(Value::Null);
    }
    // The longest public suffix the host ends with; without one in the
    // list, its last label.
    let suffix = (2..=3)
        .rev()
        .filter(|&n| n <= labels.len())
        .find(|&n| MULTI_PART_TLDS.contains(labels[labels.len() - n..].join(".").as_str()))
        .unwrap_or(1);
    if labels.len() <= suffix {
        return Ok(Value::Null); // nobody registers the suffix itself
    }
    Ok(Value::String(labels[labels.len() - suffix - 1..].join(".")))
}

fn url_join(name: &str, args: &[Value]) -> DbResult<Value> {
    if args.len() != 2 {
        return Err(arity(name, "2"));
    }
    if args[0].is_null() || args[1].is_null() {
        return Ok(Value::Null);
    }
    let base_raw = require_str(name, &args[0])?.trim();
    let rel_raw = require_str(name, &args[1])?.trim();
    let base = Url::parse(base_raw)
        .map_err(|e| DbError::ExecutionError(format!("{name}: invalid base URL: {e}")))?;
    let joined = base
        .join(rel_raw)
        .map_err(|e| DbError::ExecutionError(format!("{name}: cannot join URL: {e}")))?;
    Ok(Value::String(joined.to_string()))
}

fn is_json(name: &str, args: &[Value]) -> DbResult<Value> {
    if args.len() != 1 {
        return Err(arity(name, "1"));
    }
    let Some(s) = args[0].as_str() else {
        return Ok(Value::Bool(false));
    };
    Ok(Value::Bool(serde_json::from_str::<Value>(s).is_ok()))
}

fn try_parse_json(name: &str, args: &[Value]) -> DbResult<Value> {
    if args.len() != 1 {
        return Err(arity(name, "1"));
    }
    let Some(s) = args[0].as_str() else {
        return Ok(Value::Null);
    };
    Ok(serde_json::from_str::<Value>(s).unwrap_or(Value::Null))
}

fn is_domain(name: &str, args: &[Value]) -> DbResult<Value> {
    if args.len() != 1 {
        return Err(arity(name, "1"));
    }
    let Some(raw) = args[0].as_str() else {
        return Ok(Value::Bool(false));
    };
    let s = raw.trim().trim_end_matches('.');
    if s.is_empty() || s.len() > 253 {
        return Ok(Value::Bool(false));
    }
    let labels: Vec<&str> = s.split('.').collect();
    if labels.len() < 2 {
        return Ok(Value::Bool(false));
    }
    for label in &labels {
        if label.is_empty() || label.len() > 63 {
            return Ok(Value::Bool(false));
        }
        if label.starts_with('-') || label.ends_with('-') {
            return Ok(Value::Bool(false));
        }
        if !label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Ok(Value::Bool(false));
        }
    }
    let tld = labels[labels.len() - 1];
    if tld.len() < 2 || tld.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(Value::Bool(false));
    }
    Ok(Value::Bool(true))
}

fn is_slug(name: &str, args: &[Value]) -> DbResult<Value> {
    if args.len() != 1 {
        return Err(arity(name, "1"));
    }
    let Some(s) = args[0].as_str() else {
        return Ok(Value::Bool(false));
    };
    if s.is_empty() || s.starts_with('-') || s.ends_with('-') {
        return Ok(Value::Bool(false));
    }
    let mut prev_dash = false;
    for b in s.bytes() {
        if b == b'-' {
            if prev_dash {
                return Ok(Value::Bool(false));
            }
            prev_dash = true;
        } else if b.is_ascii_lowercase() || b.is_ascii_digit() {
            prev_dash = false;
        } else {
            return Ok(Value::Bool(false));
        }
    }
    Ok(Value::Bool(true))
}

fn is_hex_color(name: &str, args: &[Value]) -> DbResult<Value> {
    if args.len() != 1 {
        return Err(arity(name, "1"));
    }
    let Some(s) = args[0].as_str() else {
        return Ok(Value::Bool(false));
    };
    let Some(hex) = s.strip_prefix('#') else {
        return Ok(Value::Bool(false));
    };
    let valid_len = matches!(hex.len(), 3 | 4 | 6 | 8);
    Ok(Value::Bool(
        valid_len && hex.bytes().all(|b| b.is_ascii_hexdigit()),
    ))
}

/// Markdown as plain text. Blocks are read line by line, then each paragraph
/// goes through [`strip_inline`]. Code is copied as it is written.
fn strip_markdown_str(input: &str) -> String {
    let labels = reference_labels(input);
    let mut out = PlainText::default();
    let mut paragraph = String::new();
    // The open code fence: its character, its length, whether it is quoted.
    let mut fence: Option<(char, usize, bool)> = None;

    for line in input.lines() {
        let unquoted = strip_quotes(line);
        let quoted = unquoted.len() != line.len();
        if let Some((mark, len, in_quote)) = fence {
            if quoted || !in_quote {
                let code = if in_quote { unquoted } else { line };
                let end = code.trim();
                if end.len() >= len && end.chars().all(|c| c == mark) {
                    fence = None;
                } else {
                    out.code(code);
                }
                continue;
            }
            fence = None; // the quote ended, and its code with it
        }
        let rule = is_rule(unquoted);
        let item = if rule { None } else { list_item(unquoted) };
        let heading = heading(unquoted);
        if rule || item.is_some() || heading.is_some() || unquoted.trim().is_empty() {
            out.paragraph(&mut paragraph, &labels);
        }
        let text = item.unwrap_or(unquoted);
        if let Some((mark, len)) = opening_fence(text) {
            out.paragraph(&mut paragraph, &labels);
            fence = Some((mark, len, quoted));
        } else if rule || text.trim().is_empty() {
            out.blank();
        } else {
            if !paragraph.is_empty() {
                paragraph.push('\n');
            }
            paragraph.push_str(heading.unwrap_or(text));
            if heading.is_some() {
                out.paragraph(&mut paragraph, &labels);
            }
        }
    }
    out.paragraph(&mut paragraph, &labels);
    out.text.trim().to_string()
}

/// The text being written, with no more than one blank line in a row
/// outside code.
#[derive(Default)]
struct PlainText {
    text: String,
    after_blank: bool,
}

impl PlainText {
    fn blank(&mut self) {
        if !self.after_blank {
            self.text.push('\n');
        }
        self.after_blank = true;
    }

    fn code(&mut self, line: &str) {
        self.text.push_str(line);
        self.text.push('\n');
        self.after_blank = false;
    }

    /// Writes the paragraph read so far, and empties it.
    fn paragraph(&mut self, paragraph: &mut String, labels: &HashSet<String>) {
        if paragraph.is_empty() {
            return;
        }
        let plain = strip_inline(paragraph, labels);
        paragraph.clear();
        if plain.trim().is_empty() {
            self.blank();
        } else {
            self.code(&plain);
        }
    }
}

/// The line without its `>` markers.
fn strip_quotes(line: &str) -> &str {
    let mut rest = line;
    while let Some(inner) = rest.trim_start().strip_prefix('>') {
        rest = inner.strip_prefix([' ', '\t']).unwrap_or(inner);
    }
    rest
}

/// `---`, `***`, `* * *`…
fn is_rule(line: &str) -> bool {
    let mut marks = line.chars().filter(|c| !c.is_whitespace());
    match marks.next() {
        Some(mark @ ('*' | '-' | '_')) => {
            let mut count = 1;
            marks.all(|c| {
                count += 1;
                c == mark
            }) && count >= 3
        }
        _ => false,
    }
}

/// What follows `marker` when a space, or nothing, comes after it.
fn after_marker(rest: &str) -> Option<&str> {
    (rest.is_empty() || rest.starts_with(char::is_whitespace)).then(|| rest.trim_start())
}

/// The text of a list item: `- a`, `* a`, `+ a`, `1. a`.
fn list_item(line: &str) -> Option<&str> {
    let line = line.trim_start();
    if let Some(rest) = line.strip_prefix(['-', '*', '+']) {
        return after_marker(rest);
    }
    let rest = line.trim_start_matches(|c: char| c.is_ascii_digit());
    if rest.len() == line.len() {
        return None;
    }
    after_marker(rest.strip_prefix('.')?)
}

/// The text of a `# heading`.
fn heading(line: &str) -> Option<&str> {
    let line = line.trim_start();
    let rest = line.trim_start_matches('#');
    if !(1..=6).contains(&(line.len() - rest.len())) {
        return None;
    }
    after_marker(rest)
}

/// The character and the length of the fence a line opens.
fn opening_fence(line: &str) -> Option<(char, usize)> {
    let line = line.trim_start();
    let mark = line.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let info = line.trim_start_matches(mark);
    let len = line.len() - info.len();
    // ```` ```a``` ```` on one line is code in the text.
    (len >= 3 && !(mark == '`' && info.contains('`'))).then_some((mark, len))
}

fn normalize_label(label: &str) -> String {
    label
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// The labels defined by `[label]: url` lines: `[a][b]` is a link only when
/// `b` is one of them, and `grid[1][2]` is text.
fn reference_labels(input: &str) -> HashSet<String> {
    input
        .lines()
        .filter_map(|line| {
            let (label, url) = strip_quotes(line)
                .trim_start()
                .strip_prefix('[')?
                .split_once("]:")?;
            let defines = !label.starts_with('^') && !url.trim().is_empty();
            defines.then(|| normalize_label(label))
        })
        .filter(|label| !label.is_empty())
        .collect()
}

/// A run of `*`, `_` or `~~`, that may open or close an emphasis.
struct Emphasis {
    mark: u8,
    /// Where what is left of the run starts, and how long it is.
    start: usize,
    left: usize,
    /// How long the run was.
    len: usize,
    opens: bool,
    closes: bool,
}

/// The text of one paragraph without its inline markers, by the rules of
/// CommonMark. Every marker removed is a byte left out of the source, so what
/// is not a marker cannot change.
///
/// One departure: `*` in `2*3*4` or `a*b*c` is kept. CommonMark reads an
/// emphasis there, and the plain text would lose the operators.
///
/// The time taken is linear in the length of the paragraph.
fn strip_inline(s: &str, labels: &HashSet<String>) -> String {
    let b = s.as_bytes();
    let run = |at: usize| b[at..].iter().take_while(|c| **c == b[at]).count();
    let mut dropped = vec![false; b.len()];

    // Each run of backticks: its length, and the next one of that length.
    let mut ticks: HashMap<usize, (usize, Option<usize>)> = HashMap::new();
    let mut starts = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'`' {
            let len = run(i);
            starts.push((i, len));
            i += len;
        } else {
            i += 1;
        }
    }
    let mut next_of_len: HashMap<usize, usize> = HashMap::new();
    for (at, len) in starts.into_iter().rev() {
        ticks.insert(at, (len, next_of_len.insert(len, at)));
    }

    let mut brackets: Vec<usize> = Vec::new();
    let mut runs: Vec<Emphasis> = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\\' if b.get(i + 1).is_some_and(u8::is_ascii_punctuation) => {
                dropped[i] = true;
                i += 2;
            }
            b'`' => match ticks.get(&i) {
                Some(&(len, Some(close))) => {
                    dropped[i..i + len].fill(true);
                    dropped[close..close + len].fill(true);
                    let code = &s[i + len..close];
                    // `` ` `` holds a backtick, not a backtick and two spaces.
                    if code.len() > 2
                        && code.starts_with(' ')
                        && code.ends_with(' ')
                        && !code.trim().is_empty()
                    {
                        dropped[i + len] = true;
                        dropped[close - 1] = true;
                    }
                    i = close + len;
                }
                _ => i += run(i),
            },
            b'[' => {
                brackets.push(i);
                i += 1;
            }
            b']' => {
                let link = brackets.pop().and_then(|open| {
                    let end =
                        link_target(s, i + 1).or_else(|| link_reference(s, open + 1, i, labels))?;
                    Some((open, end))
                });
                if let Some((open, end)) = link {
                    dropped[open] = true;
                    let escaped = open >= 2 && dropped[open - 2] && b[open - 2] == b'\\';
                    if open >= 1 && b[open - 1] == b'!' && !escaped {
                        dropped[open - 1] = true;
                    }
                    dropped[i..end].fill(true);
                    i = end;
                } else {
                    i += 1;
                }
            }
            mark @ (b'*' | b'_' | b'~') => {
                let len = run(i);
                if mark != b'~' || len == 2 {
                    runs.push(emphasis(s, i, len));
                }
                i += len;
            }
            _ => i += 1,
        }
    }
    drop_emphasis(runs, &mut dropped);

    s.char_indices()
        .filter(|(at, _)| !dropped[*at])
        .map(|(_, c)| c)
        .collect()
}

/// Whether the run of `len` marks at `at` can open or close an emphasis:
/// what CommonMark calls left- and right-flanking.
fn emphasis(s: &str, at: usize, len: usize) -> Emphasis {
    let mark = s.as_bytes()[at];
    let before = s[..at].chars().next_back().unwrap_or(' ');
    let after = s[at + len..].chars().next().unwrap_or(' ');
    let punctuation = |c: char| !c.is_alphanumeric() && !c.is_whitespace();
    let left = !after.is_whitespace()
        && (!punctuation(after) || before.is_whitespace() || punctuation(before));
    let right = !before.is_whitespace()
        && (!punctuation(before) || after.is_whitespace() || punctuation(after));
    let (mut opens, mut closes) = (left, right);
    match mark {
        // `my_var_name`
        b'_' => {
            opens = left && (!right || punctuation(before));
            closes = right && (!left || punctuation(after));
        }
        // `2*3*4`, `2**8`, `a*b*c`. Not `a**b**c`, nor scripts that put no
        // space between words.
        b'*' => {
            let words = before.is_ascii_alphanumeric() && after.is_ascii_alphanumeric();
            let numbers = before.is_ascii_digit() && after.is_ascii_digit();
            if numbers || (words && len == 1) {
                opens = false;
                closes = false;
            }
        }
        _ => {}
    }
    Emphasis {
        mark,
        start: at,
        left: len,
        len,
        opens,
        closes,
    }
}

/// Pairs the runs that open an emphasis with those that close it, and drops
/// the marks of each pair.
fn drop_emphasis(runs: Vec<Emphasis>, dropped: &mut [bool]) {
    let mut open: Vec<Emphasis> = Vec::new();
    // For each kind of closing run, how many of `open` are known not to
    // match it: without it, runs that match nothing cost a full search each.
    let mut searched = [0usize; 18];
    for mut run in runs {
        while run.closes && run.left > 0 {
            let mark = match run.mark {
                b'*' => 0,
                b'_' => 1,
                _ => 2,
            };
            let kind = mark * 6 + usize::from(run.opens) * 3 + run.len % 3;
            let found = (searched[kind]..open.len()).rev().find(|&at| {
                let other = &open[at];
                let ambiguous = (other.closes || run.opens)
                    && (other.len + run.len).is_multiple_of(3)
                    && !run.len.is_multiple_of(3);
                other.mark == run.mark && !ambiguous
            });
            let Some(at) = found else {
                searched[kind] = open.len();
                break;
            };
            open.truncate(at + 1);
            let other = &mut open[at];
            let marks = if other.left >= 2 && run.left >= 2 {
                2
            } else {
                1
            };
            let end = other.start + other.left;
            dropped[end - marks..end].fill(true);
            dropped[run.start..run.start + marks].fill(true);
            other.left -= marks;
            run.start += marks;
            run.left -= marks;
            if other.left == 0 {
                open.pop();
            }
            for count in &mut searched {
                *count = (*count).min(open.len());
            }
        }
        if run.opens && run.left > 0 {
            open.push(run);
        }
    }
}

/// The end of the `(url "title")` that starts at `at`.
fn link_target(s: &str, at: usize) -> Option<usize> {
    let b = s.as_bytes();
    if b.get(at) != Some(&b'(') {
        return None;
    }
    // The depth is bounded as in the reference implementation, which also
    // bounds how often a character is read again by links inside links.
    let mut depth = 0usize;
    let mut i = at;
    let end = loop {
        match b.get(i)? {
            b'\\' => i += 1,
            b'(' if depth == 32 => return None,
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    break i;
                }
            }
            _ => {}
        }
        i += 1;
    };
    let inner = s[at + 1..end].trim();
    let title = match inner.strip_prefix('<') {
        Some(url) => url.split_once('>')?.1.trim_start(),
        None => inner
            .split_once(char::is_whitespace)
            .map_or("", |(_, title)| title.trim_start()),
    };
    // `[see](this is a remark)` is not a link.
    let is_title = title.is_empty()
        || (title.len() >= 2
            && [('"', '"'), ('\'', '\''), ('(', ')')]
                .iter()
                .any(|(open, close)| title.starts_with(*open) && title.ends_with(*close)));
    is_title.then_some(end + 1)
}

/// The end of the `[label]` that follows the text between `from` and `to`.
fn link_reference(s: &str, from: usize, to: usize, labels: &HashSet<String>) -> Option<usize> {
    const LONGEST_LABEL: usize = 999;
    if labels.is_empty() {
        return None;
    }
    let rest = s[to + 1..].strip_prefix('[')?;
    let len = rest.find(['[', ']'])?;
    if rest.as_bytes()[len] != b']' {
        return None;
    }
    // `[label][]` is its own label.
    let label = if len == 0 { &s[from..to] } else { &rest[..len] };
    (label.len() <= LONGEST_LABEL && labels.contains(&normalize_label(label)))
        .then_some(to + 1 + len + 2)
}

fn strip_markdown(name: &str, args: &[Value]) -> DbResult<Value> {
    if args.len() != 1 {
        return Err(arity(name, "1"));
    }
    if args[0].is_null() {
        return Ok(Value::Null);
    }
    let s = require_str(name, &args[0])?;
    Ok(Value::String(strip_markdown_str(s)))
}

fn reading_time(name: &str, args: &[Value]) -> DbResult<Value> {
    if args.is_empty() || args.len() > 2 {
        return Err(arity(name, "1-2"));
    }
    if args[0].is_null() {
        return Ok(Value::Null);
    }
    let s = require_str(name, &args[0])?;
    let wpm = match args.get(1) {
        None | Some(Value::Null) => 200.0,
        Some(v) => v.as_f64().filter(|&n| n > 0.0).ok_or_else(|| {
            DbError::ExecutionError(format!("{name}: wpm must be a positive number"))
        })?,
    };
    let plain = strip_markdown_str(s);
    let words = plain.split_whitespace().count();
    if words == 0 {
        return Ok(Value::Number(0.into()));
    }
    let minutes = (words as f64 / wpm).ceil() as u64;
    Ok(Value::Number(minutes.max(1).into()))
}

fn initials(name: &str, args: &[Value]) -> DbResult<Value> {
    if args.is_empty() || args.len() > 2 {
        return Err(arity(name, "1-2"));
    }
    if args[0].is_null() {
        return Ok(Value::Null);
    }
    let s = require_str(name, &args[0])?;
    let max_len = match args.get(1) {
        None | Some(Value::Null) => 2usize,
        Some(v) => v.as_u64().ok_or_else(|| {
            DbError::ExecutionError(format!("{name}: max_len must be a non-negative integer"))
        })? as usize,
    };
    let mut out = String::new();
    for part in s.split(|c: char| c.is_whitespace() || c == '-') {
        if let Some(ch) = part.chars().find(|c| c.is_alphanumeric()) {
            for up in ch.to_uppercase() {
                out.push(up);
            }
            if max_len > 0 && out.chars().count() >= max_len {
                break;
            }
        }
    }
    Ok(Value::String(out))
}

fn mask_segment(seg: &str) -> String {
    let chars: Vec<char> = seg.chars().collect();
    match chars.len() {
        0 => String::new(),
        1 => "*".to_string(),
        2 => format!("{}*", chars[0]),
        _ => format!("{}***", chars[0]),
    }
}

fn mask_email(name: &str, args: &[Value]) -> DbResult<Value> {
    if args.len() != 1 {
        return Err(arity(name, "1"));
    }
    if args[0].is_null() {
        return Ok(Value::Null);
    }
    let raw = require_str(name, &args[0])?.trim();
    let Some((local, domain)) = raw.split_once('@') else {
        return Ok(Value::String(mask_segment(raw)));
    };
    let masked_local = mask_segment(local);
    let masked_domain = if let Some((name_part, tld)) = domain.rsplit_once('.') {
        format!("{}.{tld}", mask_segment(name_part))
    } else {
        mask_segment(domain)
    };
    Ok(Value::String(format!("{masked_local}@{masked_domain}")))
}

fn mask_phone(name: &str, args: &[Value]) -> DbResult<Value> {
    if args.len() != 1 {
        return Err(arity(name, "1"));
    }
    if args[0].is_null() {
        return Ok(Value::Null);
    }
    let raw = require_str(name, &args[0])?;
    // Digits of any script: `٠٦١٢` is as much a phone number as `0612`.
    let total_digits = raw.chars().filter(|c| c.is_numeric()).count();
    let keep_tail = if total_digits > 4 {
        4
    } else {
        total_digits.min(2)
    };
    let mask_count = total_digits.saturating_sub(keep_tail);
    let mut seen = 0usize;
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_numeric() {
            if seen < mask_count {
                out.push('*');
            } else {
                out.push(ch);
            }
            seen += 1;
        } else {
            out.push(ch);
        }
    }
    Ok(Value::String(out))
}

fn pluralize(name: &str, args: &[Value]) -> DbResult<Value> {
    if args.len() < 2 || args.len() > 3 {
        return Err(arity(name, "2-3"));
    }
    if args[0].is_null() {
        return Ok(Value::Null);
    }
    let count = args[0]
        .as_f64()
        .ok_or_else(|| DbError::ExecutionError(format!("{name}: count must be a number")))?;
    let singular = require_str(name, &args[1])?;
    if (count.abs() - 1.0).abs() < f64::EPSILON {
        return Ok(Value::String(singular.to_string()));
    }
    let plural = match args.get(2) {
        Some(v) if !v.is_null() => require_str(name, v)?.to_string(),
        _ => format!("{singular}s"),
    };
    Ok(Value::String(plural))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(name: &str, args: Vec<Value>) -> Value {
        evaluate(name, &args)
            .expect("should not error")
            .expect("should be handled")
    }

    #[test]
    fn html_escape_unescape_roundtrip() {
        let raw = r#"<script>alert("x" & 'y')</script>"#;
        let esc = call("ESCAPE_HTML", vec![json!(raw)]);
        assert_eq!(
            esc,
            json!("&lt;script&gt;alert(&quot;x&quot; &amp; &#39;y&#39;)&lt;/script&gt;")
        );
        assert_eq!(call("UNESCAPE_HTML", vec![esc]), json!(raw));
        assert_eq!(
            call(
                "UNESCAPE_HTML",
                vec![json!("a&nbsp;b &#65; &#x42; &apos;c&apos;")]
            ),
            json!("a b A B 'c'")
        );
        assert_eq!(call("ESCAPE_HTML", vec![Value::Null]), Value::Null);
        assert_eq!(call("UNESCAPE_HTML", vec![Value::Null]), Value::Null);
    }

    #[test]
    fn base64url_and_jwt_decode() {
        let encoded = call("BASE64URL_ENCODE", vec![json!("hello?world/1+2")]);
        let s = encoded.as_str().unwrap();
        assert!(!s.contains('='));
        assert!(!s.contains('+'));
        assert!(!s.contains('/'));
        assert_eq!(
            call("BASE64URL_DECODE", vec![encoded]),
            json!("hello?world/1+2")
        );

        let h = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#);
        let p = URL_SAFE_NO_PAD.encode(r#"{"sub":"42","role":"admin"}"#);
        let token = format!("{h}.{p}.sig123");
        let decoded = call("JWT_DECODE", vec![json!(token)]);
        assert_eq!(decoded["header"]["alg"], json!("HS256"));
        assert_eq!(decoded["payload"]["sub"], json!("42"));
        assert_eq!(decoded["signature"], json!("sig123"));
        assert!(evaluate("JWT_DECODE", &[json!("not-a-jwt")]).is_err());
    }

    #[test]
    fn is_safe_url_checks() {
        assert_eq!(
            call("IS_SAFE_URL", vec![json!("https://example.com")]),
            json!(true)
        );
        assert_eq!(
            call("IS_SAFE_URL", vec![json!("/relative/path")]),
            json!(true)
        );
        assert_eq!(
            call("IS_SAFE_URL", vec![json!("mailto:a@b.com")]),
            json!(true)
        );
        assert_eq!(
            call("IS_SAFE_URL", vec![json!("javascript:alert(1)")]),
            json!(false)
        );
        assert_eq!(
            call("IS_SAFE_URL", vec![json!("  JaVa\tScRiPt:alert(1)")]),
            json!(false)
        );
        assert_eq!(
            call("IS_SAFE_URL", vec![json!("data:text/html,hi")]),
            json!(false)
        );
        assert_eq!(
            call("IS_SAFE_URL", vec![json!("vbscript:msg")]),
            json!(false)
        );
        assert_eq!(call("IS_SAFE_URL", vec![json!("")]), json!(false));
    }

    #[test]
    fn constant_time_eq_checks() {
        assert_eq!(
            call("CONSTANT_TIME_EQ", vec![json!("abc"), json!("abc")]),
            json!(true)
        );
        assert_eq!(
            call("CONSTANT_TIME_EQ", vec![json!("abc"), json!("abd")]),
            json!(false)
        );
        assert_eq!(
            call("CONSTANT_TIME_EQ", vec![json!("abc"), json!("abcd")]),
            json!(false)
        );
        assert_eq!(
            call("CONSTANT_TIME_EQ", vec![Value::Null, json!("a")]),
            json!(false)
        );
    }

    #[test]
    fn email_and_url_helpers() {
        assert_eq!(
            call("NORMALIZE_EMAIL", vec![json!("J.Doe+news@GoogleMail.COM")]),
            json!("jdoe@gmail.com")
        );
        assert_eq!(
            call("NORMALIZE_EMAIL", vec![json!("Alice+tag@Outlook.com")]),
            json!("alice@outlook.com")
        );
        assert_eq!(
            call(
                "NORMALIZE_URL",
                vec![json!(
                    "https://EXAMPLE.com/blog/?utm_source=x&b=2&fbclid=1&a=1#top"
                )]
            ),
            json!("https://example.com/blog?a=1&b=2")
        );
        assert_eq!(
            call(
                "REGISTERABLE_DOMAIN",
                vec![json!("https://app.eu.example.com/foo")]
            ),
            json!("example.com")
        );
        assert_eq!(
            call(
                "REGISTERABLE_DOMAIN",
                vec![json!("sub.shop.co.uk:8080/cart")]
            ),
            json!("shop.co.uk")
        );
        assert_eq!(
            call("REGISTERABLE_DOMAIN", vec![json!("127.0.0.1")]),
            Value::Null
        );
        assert_eq!(
            call(
                "URL_JOIN",
                vec![json!("https://example.com/api/v1/"), json!("users?page=2")]
            ),
            json!("https://example.com/api/v1/users?page=2")
        );
    }

    #[test]
    fn validators_and_lenient_json() {
        assert_eq!(call("IS_JSON", vec![json!(r#"{"a":1}"#)]), json!(true));
        assert_eq!(call("IS_JSON", vec![json!("{bad")]), json!(false));
        assert_eq!(
            call("TRY_PARSE_JSON", vec![json!(r#"[1,2]"#)]),
            json!([1, 2])
        );
        assert_eq!(call("TRY_PARSE_JSON", vec![json!("{bad")]), Value::Null);

        assert_eq!(
            call("IS_DOMAIN", vec![json!("app.example.com")]),
            json!(true)
        );
        assert_eq!(call("IS_DOMAIN", vec![json!("-bad.com")]), json!(false));
        assert_eq!(call("IS_DOMAIN", vec![json!("localhost")]), json!(false));

        assert_eq!(
            call("IS_SLUG", vec![json!("mon-article-2026")]),
            json!(true)
        );
        assert_eq!(call("IS_SLUG", vec![json!("Mon--Article")]), json!(false));
        assert_eq!(call("IS_SLUG", vec![json!("-lead")]), json!(false));

        assert_eq!(call("IS_HEX_COLOR", vec![json!("#fff")]), json!(true));
        assert_eq!(call("IS_HEX_COLOR", vec![json!("#1A2b3C80")]), json!(true));
        assert_eq!(call("IS_HEX_COLOR", vec![json!("#12345")]), json!(false));
        assert_eq!(call("IS_HEX_COLOR", vec![json!("fff")]), json!(false));
    }

    #[test]
    fn ui_cms_and_privacy_helpers() {
        let md = "# Title\n\nHello **world** with [link](https://example.com) and `code`.";
        assert_eq!(
            call("STRIP_MARKDOWN", vec![json!(md)]),
            json!("Title\n\nHello world with link and code.")
        );
        assert_eq!(call("READING_TIME", vec![json!("")]), json!(0));
        assert_eq!(call("READING_TIME", vec![json!("one two three")]), json!(1));
        assert_eq!(
            call(
                "READING_TIME",
                vec![json!(vec!["word"; 401].join(" ")), json!(200)]
            ),
            json!(3)
        );
        assert_eq!(
            call("INITIALS", vec![json!("Marie-Claire Dupont")]),
            json!("MC")
        );
        assert_eq!(
            call("INITIALS", vec![json!("Marie-Claire Dupont"), json!(3)]),
            json!("MCD")
        );
        assert_eq!(
            call("MASK_EMAIL", vec![json!("jean.dupont@gmail.com")]),
            json!("j***@g***.com")
        );
        assert_eq!(
            call("MASK_PHONE", vec![json!("+33 6 12 34 56 78")]),
            json!("+** * ** ** 56 78")
        );
        assert_eq!(
            call("PLURALIZE", vec![json!(1), json!("article")]),
            json!("article")
        );
        assert_eq!(
            call("PLURALIZE", vec![json!(3), json!("article")]),
            json!("articles")
        );
        assert_eq!(
            call(
                "PLURALIZE",
                vec![json!(2), json!("cheval"), json!("chevaux")]
            ),
            json!("chevaux")
        );
    }

    fn check(name: &str, cases: &[(&str, Value)]) {
        for (input, expected) in cases {
            assert_eq!(
                &call(name, vec![json!(input)]),
                expected,
                "{name}({input:?})"
            );
        }
    }

    #[test]
    fn mask_phone_masks_the_digits_of_every_script() {
        check(
            "MASK_PHONE",
            &[
                ("٠٦١٢٣٤٥٦٧٨", json!("******٥٦٧٨")),
                ("+९१ ९८७६५ ४३२१०", json!("+** ***** *३२१०")),
                ("０６-１２３４", json!("**-１２３４")),
                ("06 ١٢ 34 56", json!("** ** 34 56")),
                ("1234", json!("**34")),
                ("no number", json!("no number")),
            ],
        );
    }

    #[test]
    fn unescape_html_leaves_what_is_not_an_entity() {
        check(
            "UNESCAPE_HTML",
            &[
                ("&&amp;&", json!("&&&")),
                ("a & b; c", json!("a & b; c")),
                ("&#+65; &#x+41; &#; &#x;", json!("&#+65; &#x+41; &#; &#x;")),
                ("&é&#233;;", json!("&éé;")),
                ("&éééééééé;", json!("&éééééééé;")),
                ("&#0000000065;", json!("A")),
            ],
        );
    }

    #[test]
    fn normalize_url_keeps_what_the_parameters_say() {
        check(
            "NORMALIZE_URL",
            &[
                (
                    "https://a.fr/?tag=z&tag=a",
                    json!("https://a.fr/?tag=z&tag=a"),
                ),
                (
                    "https://a.fr/?b=1&tag=z&a=2&tag=a",
                    json!("https://a.fr/?a=2&b=1&tag=z&tag=a"),
                ),
                ("https://a.fr/?flag", json!("https://a.fr/?flag")),
                ("https://a.fr/?flag=", json!("https://a.fr/?flag=")),
                ("https://a.fr/?q=%FF", json!("https://a.fr/?q=%FF")),
                (
                    "https://a.fr/?q=a%26b%3Dc",
                    json!("https://a.fr/?q=a%26b%3Dc"),
                ),
                (
                    "https://a.fr/?UTM_Source=x&%66bclid=1",
                    json!("https://a.fr/"),
                ),
                ("https://a.fr/x/?&", json!("https://a.fr/x")),
            ],
        );
    }

    #[test]
    fn registerable_domain_knows_suffixes_and_hosts() {
        let com = json!("example.com");
        check(
            "REGISTERABLE_DOMAIN",
            &[
                ("co.uk", Value::Null),
                ("https://github.io/", Value::Null),
                ("com", Value::Null),
                ("s3.amazonaws.com", Value::Null),
                ("a.b.s3.amazonaws.com", json!("b.s3.amazonaws.com")),
                ("www.amazonaws.com", json!("amazonaws.com")),
                ("user:secret@www.example.com:80/x", com.clone()),
                ("https://user:secret@www.example.com/x", com.clone()),
                ("www.example.com.", com.clone()),
                ("https://www.example.com./", com.clone()),
                ("www.example.com/?next=https://other.org", com.clone()),
                ("//cdn.example.com/x.js", com.clone()),
                ("/index.html", Value::Null),
                ("a..com", Value::Null),
                ("not a host.com", Value::Null),
                ("http://[::1]/", Value::Null),
                ("[::1]:80", Value::Null),
                ("192.168.0.1:80", Value::Null),
            ],
        );
    }

    #[test]
    fn strip_markdown_removes_markers_and_nothing_else() {
        check(
            "STRIP_MARKDOWN",
            &[
                // Words that hold a marker.
                ("my_var_name and _x_", json!("my_var_name and x")),
                (
                    "2*3*4 = 24, 2**8, a * b * c",
                    json!("2*3*4 = 24, 2**8, a * b * c"),
                ),
                ("5 * 3 and *that*", json!("5 * 3 and that")),
                ("https://a.fr/x_y_z", json!("https://a.fr/x_y_z")),
                (
                    "grid[1][2] and f[i](x, y)",
                    json!("grid[1][2] and f[i](x, y)"),
                ),
                (r"\*kept\* \[a\](b)", json!("*kept* [a](b)")),
                // Emphasis.
                (
                    "***a*** **b *c* d** __e__ ~~f~~ ~g",
                    json!("a b c d e f ~g"),
                ),
                (
                    "_two words_, un**bel**ievable",
                    json!("two words, unbelievable"),
                ),
                ("这是**重要**的", json!("这是重要的")),
                ("**open and *closed*", json!("**open and closed")),
                ("*one\n\ntwo*", json!("*one\n\ntwo*")),
                // Code.
                ("`a_b_c **x**` and `` ` ``", json!("a_b_c **x** and `")),
                (
                    "```py\n# note\n- 1\n__init__ = a*b*c\n\n\n\nx\n```\n**y**",
                    json!("# note\n- 1\n__init__ = a*b*c\n\n\n\nx\ny"),
                ),
                ("~~~\n```\n~~~\n*a*", json!("```\na")),
                ("> ```\n> a_b_\n*c*", json!("a_b_\nc")),
                ("- ```\n  *x*\n  ```\n- *y*", json!("*x*\ny")),
                // Lists and blocks.
                ("Intro\n\n- a\n- b\n\nEnd", json!("Intro\n\na\nb\n\nEnd")),
                ("Intro\n\n1. a\n   * b", json!("Intro\n\na\nb")),
                ("a\n\n* * *\n\nb", json!("a\n\nb")),
                ("> > # T\n> text", json!("T\ntext")),
                ("#hashtag", json!("#hashtag")),
                // Links.
                ("[a *b*](c_d_e) ![i](u \"t\")", json!("a b i")),
                ("[![badge](a)](b)", json!("badge")),
                ("[w](https://x.org/a_(b))!", json!("w!")),
                ("[a][Ref] [ref][]\n\n[ref]: /u", json!("a ref\n\n[ref]: /u")),
                ("[see](this is a remark)", json!("[see](this is a remark)")),
                ("", json!("")),
            ],
        );
    }

    /// Each of these once cost, or could cost, a search to the end of the
    /// text for every character: minutes at this size instead of milliseconds.
    #[test]
    fn long_hostile_texts_take_linear_time() {
        let started = std::time::Instant::now();
        let n = 1_000_000;
        call("UNESCAPE_HTML", vec![json!("&".repeat(n))]);
        for unit in [
            "*a ", "a* ", "*a_ ", "_a* ", "**a*", "[", "]", "[a](", "[a](b ", "[a][", "![", "`a``",
            "> ", "- ", "~~a ", "\\", "(", "a**b",
        ] {
            let text = unit.repeat(n / unit.len());
            call("STRIP_MARKDOWN", vec![json!(text)]);
            call("STRIP_MARKDOWN", vec![json!(format!("[a]: b\n\n{text}"))]);
        }
        let ticks: String = (1..1400).map(|len| "`".repeat(len) + " ").collect();
        call("STRIP_MARKDOWN", vec![json!(ticks)]);
        let nested = "[a](".repeat(n / 8) + " x" + &")".repeat(n / 8);
        call("STRIP_MARKDOWN", vec![json!(nested)]);
        let took = started.elapsed();
        assert!(took < std::time::Duration::from_secs(20), "{took:?}");
    }
}
