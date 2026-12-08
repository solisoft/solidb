//! `PARSE_USER_AGENT(text)`: the browser, the system and the kind of device
//! a `User-Agent` header names, for counting visits by browser or by phone
//! and desktop.
//!
//! The header is read by the tokens browsers have written for years, in the
//! order that tells them apart (Edge and Opera also write `Chrome/`, Chrome
//! also writes `Safari/`). It does not use a database of devices: the model
//! of a phone is not given, and a browser that pretends to be another one is
//! taken at its word.

use crate::error::{DbError, DbResult};
use serde_json::{json, Value};

/// The version that follows `token` in `ua` (`Firefox/` gives `121.0`), with
/// underscores read as dots (`10_15_7`).
fn version_after(ua: &str, token: &str) -> Option<String> {
    let at = ua.find(token)? + token.len();
    let v: String = ua[at..]
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.' || *c == '_')
        .map(|c| if c == '_' { '.' } else { c })
        .collect();
    let v = v.trim_end_matches('.').to_string();
    (!v.is_empty()).then_some(v)
}

/// Robots by the token they announce themselves with, most precise first.
const BOTS: &[(&str, &str)] = &[
    ("googlebot", "Googlebot"),
    ("bingbot", "Bingbot"),
    ("duckduckbot", "DuckDuckBot"),
    ("baiduspider", "Baiduspider"),
    ("yandexbot", "YandexBot"),
    ("applebot", "Applebot"),
    ("facebookexternalhit", "Facebook"),
    ("twitterbot", "Twitterbot"),
    ("linkedinbot", "LinkedInBot"),
    ("slackbot", "Slackbot"),
    ("gptbot", "GPTBot"),
    ("claudebot", "ClaudeBot"),
    ("ahrefsbot", "AhrefsBot"),
    ("semrushbot", "SemrushBot"),
    ("headlesschrome", "HeadlessChrome"),
    ("curl/", "curl"),
    ("wget/", "Wget"),
    ("python-requests", "python-requests"),
    ("go-http-client", "Go-http-client"),
];

/// A token any other robot writes.
const BOT_WORDS: &[&str] = &["bot", "crawler", "spider", "slurp", "scraper"];

/// The product of the header that ends with a robot word (`MyCrawler/1.0`,
/// `AdsBot-Google`), as written. A word followed by a space or a letter is
/// not one: `CUBOT X30` is a phone, `Bottle` is not a robot.
fn robot_product(ua: &str) -> Option<&str> {
    let lower = ua.to_ascii_lowercase();
    for word in BOT_WORDS {
        let mut from = 0;
        while let Some(at) = lower[from..].find(word) {
            let end = from + at + word.len();
            let next = lower[end..].chars().next();
            if next.is_none_or(|c| !c.is_alphanumeric() && !c.is_whitespace()) {
                let start = ua[..end]
                    .rfind(|c: char| c.is_whitespace() || matches!(c, ';' | '(' | ',' | '+'))
                    .map_or(0, |i| i + 1);
                let rest = &ua[start..];
                let product = rest.split(['/', ';', ')', ' ']).next().unwrap_or(rest);
                if !product.is_empty() {
                    return Some(product);
                }
            }
            from = end;
        }
    }
    None
}

fn browser(ua: &str) -> (Option<&'static str>, Option<String>) {
    // Order matters: each of these also writes the tokens of those below.
    let known: &[(&str, &str)] = &[
        ("EdgA/", "Edge"),
        ("EdgiOS/", "Edge"),
        ("Edg/", "Edge"),
        ("Edge/", "Edge"),
        ("OPR/", "Opera"),
        ("SamsungBrowser/", "Samsung Internet"),
        ("YaBrowser/", "Yandex Browser"),
        ("Vivaldi/", "Vivaldi"),
        ("FxiOS/", "Firefox"),
        ("Firefox/", "Firefox"),
        ("CriOS/", "Chrome"),
        ("Chrome/", "Chrome"),
    ];
    for (token, name) in known {
        if ua.contains(token) {
            return (Some(name), version_after(ua, token));
        }
    }
    if ua.contains("Safari/") && (ua.contains("Version/") || ua.contains("AppleWebKit")) {
        return (Some("Safari"), version_after(ua, "Version/"));
    }
    if ua.contains("MSIE ") {
        return (Some("Internet Explorer"), version_after(ua, "MSIE "));
    }
    if ua.contains("Trident/") {
        return (Some("Internet Explorer"), version_after(ua, "rv:"));
    }
    (None, None)
}

fn system(ua: &str) -> (Option<&'static str>, Option<String>) {
    if let Some(nt) = version_after(ua, "Windows NT ") {
        // Windows 11 still writes 10.0.
        let name = match nt.as_str() {
            "10.0" => "10",
            "6.3" => "8.1",
            "6.2" => "8",
            "6.1" => "7",
            "6.0" => "Vista",
            "5.1" | "5.2" => "XP",
            _ => return (Some("Windows"), Some(nt)),
        };
        return (Some("Windows"), Some(name.to_string()));
    }
    if ua.contains("iPhone") || ua.contains("iPad") || ua.contains("iPod") {
        let v = version_after(ua, "iPhone OS ").or_else(|| version_after(ua, "CPU OS "));
        return (Some("iOS"), v);
    }
    if ua.contains("Android") {
        return (Some("Android"), version_after(ua, "Android "));
    }
    if ua.contains("CrOS") {
        return (Some("ChromeOS"), None);
    }
    if ua.contains("Mac OS X") || ua.contains("Macintosh") {
        return (Some("macOS"), version_after(ua, "Mac OS X "));
    }
    if ua.contains("Linux") || ua.contains("X11") {
        return (Some("Linux"), None);
    }
    (None, None)
}

pub fn parse_user_agent(args: &[Value]) -> DbResult<Value> {
    const NAME: &str = "PARSE_USER_AGENT";
    if args.len() != 1 {
        return Err(DbError::ExecutionError(format!(
            "{NAME} requires 1 argument: the text of a User-Agent header"
        )));
    }
    let ua = match &args[0] {
        Value::Null => return Ok(Value::Null),
        Value::String(s) => s.trim(),
        other => {
            return Err(DbError::ExecutionError(format!(
                "{NAME}: expects text, not {}",
                super::misc::type_name(other)
            )))
        }
    };
    let lower = ua.to_ascii_lowercase();
    let (os, os_version) = system(ua);
    let robot = BOTS
        .iter()
        .find(|(token, _)| lower.contains(token))
        .map(|(_, name)| *name)
        // An unknown robot is named by its own product.
        .or_else(|| robot_product(ua));
    if let Some(name) = robot {
        return Ok(json!({
            "browser": name,
            "browser_version": Value::Null,
            "os": os,
            "os_version": os_version,
            "device": "bot",
            "bot": true,
        }));
    }
    let (browser, browser_version) = browser(ua);
    let device = if browser.is_none() && os.is_none() {
        // Nothing known in it: no guess at the device either.
        Value::Null
    } else if ua.contains("iPad")
        || ua.contains("Tablet")
        || (ua.contains("Android") && !ua.contains("Mobile"))
    {
        json!("tablet")
    } else if ua.contains("Mobi") || ua.contains("iPhone") || ua.contains("iPod") {
        json!("mobile")
    } else {
        json!("desktop")
    };
    Ok(json!({
        "browser": browser,
        "browser_version": browser_version,
        "os": os,
        "os_version": os_version,
        "device": device,
        "bot": false,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ua(text: &str) -> Value {
        parse_user_agent(&[json!(text)]).unwrap()
    }

    fn brief(v: &Value) -> String {
        format!(
            "{} {} | {} {} | {}",
            v["browser"].as_str().unwrap_or("-"),
            v["browser_version"].as_str().unwrap_or("-"),
            v["os"].as_str().unwrap_or("-"),
            v["os_version"].as_str().unwrap_or("-"),
            v["device"].as_str().unwrap_or("-"),
        )
    }

    #[test]
    fn browsers_and_systems() {
        for (text, want) in [
            (
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36",
                "Chrome 120.0.0.0 | Windows 10 | desktop",
            ),
            (
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36 Edg/120.0.2210.91",
                "Edge 120.0.2210.91 | Windows 10 | desktop",
            ),
            (
                "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.2 Safari/605.1.15",
                "Safari 17.2 | macOS 10.15.7 | desktop",
            ),
            (
                "Mozilla/5.0 (X11; Ubuntu; Linux x86_64; rv:121.0) Gecko/20100101 Firefox/121.0",
                "Firefox 121.0 | Linux - | desktop",
            ),
            (
                "Mozilla/5.0 (iPhone; CPU iPhone OS 17_2 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.2 Mobile/15E148 Safari/604.1",
                "Safari 17.2 | iOS 17.2 | mobile",
            ),
            (
                "Mozilla/5.0 (iPad; CPU OS 16_6 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) CriOS/120.0.6099.119 Mobile/15E148 Safari/604.1",
                "Chrome 120.0.6099.119 | iOS 16.6 | tablet",
            ),
            (
                "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.6099.144 Mobile Safari/537.36",
                "Chrome 120.0.6099.144 | Android 14 | mobile",
            ),
            (
                "Mozilla/5.0 (Linux; Android 13; SM-X700) AppleWebKit/537.36 (KHTML, like Gecko) SamsungBrowser/23.0 Chrome/115.0.0.0 Safari/537.36",
                "Samsung Internet 23.0 | Android 13 | tablet",
            ),
            (
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36 OPR/106.0.0.0",
                "Opera 106.0.0.0 | Windows 10 | desktop",
            ),
            (
                "Mozilla/5.0 (Windows NT 6.1; Trident/7.0; rv:11.0) like Gecko",
                "Internet Explorer 11.0 | Windows 7 | desktop",
            ),
            (
                "Mozilla/5.0 (X11; CrOS x86_64 14541.0.0) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36",
                "Chrome 120.0.0.0 | ChromeOS - | desktop",
            ),
        ] {
            let got = ua(text);
            assert_eq!(brief(&got), want, "{text}");
            assert_eq!(got["bot"], json!(false));
        }
    }

    #[test]
    fn robots() {
        let g = ua("Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)");
        assert_eq!(g["browser"], json!("Googlebot"));
        assert_eq!(g["device"], json!("bot"));
        assert_eq!(g["bot"], json!(true));
        assert_eq!(ua("curl/8.4.0")["browser"], json!("curl"));
        assert_eq!(
            ua("MyCrawler/1.0 (+https://example.com)")["browser"],
            json!("MyCrawler")
        );
        assert_eq!(ua("MyCrawler/1.0")["bot"], json!(true));
        assert_eq!(
            ua("Mozilla/5.0 (compatible; SomeSpider/1.0; +https://example.com)")["browser"],
            json!("SomeSpider")
        );
        assert_eq!(
            ua("Mozilla/5.0 (Linux; Android 11) AdsBot-Google-Mobile")["browser"],
            json!("AdsBot-Google-Mobile")
        );
        // A phone whose name holds "bot" is a phone.
        let cubot = ua("Mozilla/5.0 (Linux; Android 10; CUBOT X30) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Mobile Safari/537.36");
        assert_eq!(cubot["bot"], json!(false));
        assert_eq!(cubot["device"], json!("mobile"));
    }

    #[test]
    fn edges() {
        let unknown = ua("SomethingElse");
        assert_eq!(unknown["browser"], Value::Null);
        assert_eq!(unknown["device"], Value::Null);
        assert_eq!(ua("")["device"], Value::Null);
        assert_eq!(parse_user_agent(&[Value::Null]).unwrap(), Value::Null);
        assert!(parse_user_agent(&[json!(1)]).is_err());
        assert!(parse_user_agent(&[]).is_err());
    }
}
