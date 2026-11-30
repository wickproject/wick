//! Reuse of AWS WAF challenge tokens.
//!
//! An AWS WAF "challenge" (IMDb, Amazon, wowhead...) answers any request
//! without a valid `aws-waf-token` cookie with an HTTP 202 page whose
//! script solves a proof of work and sets the cookie. Cronet can't run that
//! script, so the first fetch of such a site needs the CEF renderer. The
//! token it earns works from any client on the same machine until it
//! expires, so later fetches send it over Cronet: about 0.2 s instead of a
//! 7 s render.
//!
//! The renderer (protocol v4-waf-token) appends the token to its DOM dump
//! as `<!--wick-aws-waf-token:...-->`; `cef.rs` strips it and calls
//! [`store`]. `engine.rs` adds the cookie to Cronet requests and calls
//! [`forget`] when a request that carried a token is challenged anyway.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

pub(crate) const TRAILER_START: &str = "<!--wick-aws-waf-token:";

/// Upper bound on a token's life here. A site sets its own "immunity time"
/// (AWS's default is 5 minutes, up to 3 days); past that the site
/// challenges again and [`forget`] drops the token early.
const MAX_AGE_SECS: u64 = 3 * 24 * 3600;

#[derive(serde::Serialize, serde::Deserialize, Clone)]
struct Entry {
    token: String,
    saved_at: u64,
}

static TOKENS: std::sync::LazyLock<Mutex<HashMap<String, Entry>>> =
    std::sync::LazyLock::new(|| Mutex::new(load()));

/// Tokens are scoped like the site cache: `www.imdb.com` and `m.imdb.com`
/// share `imdb.com`'s. AWS WAF sets the cookie on the domains a site lists
/// (IMDb lists `imdb.com`), which in practice is the registrable domain.
fn scope(host: &str) -> String {
    let host = host.to_ascii_lowercase();
    match crate::site_cache::parent_domain(&host) {
        Some(p) => p.to_string(),
        None => host,
    }
}

/// Only characters seen in AWS WAF tokens (base64 and UUID parts joined by
/// `:`), so a token can't smuggle anything into a Cookie header.
fn valid(token: &str) -> bool {
    (1..=4096).contains(&token.len())
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b':' | b'-' | b'_'))
}

/// Remove the renderer's token trailer from `html` and keep the token for
/// `host`. A dump without one (an older renderer, or a site without AWS
/// WAF) is left as it is.
pub(crate) fn take_from_render(html: &mut String, host: &str) {
    let Some(start) = html.rfind(TRAILER_START) else { return };
    let rest = &html[start + TRAILER_START.len()..];
    let Some(end) = rest.find("-->") else { return };
    // Only a trailer at the very end is the renderer's; one earlier in the
    // page is the site's own text.
    if !rest[end + 3..].trim().is_empty() {
        return;
    }
    let token = rest[..end].to_string();
    html.truncate(start);
    if valid(&token) {
        store(host, token);
    }
}

fn store(host: &str, token: String) {
    let mut map = TOKENS.lock().unwrap_or_else(|p| p.into_inner());
    let key = scope(host);
    if map.get(&key).is_some_and(|e| e.token == token) {
        return;
    }
    map.insert(key, Entry { token, saved_at: now() });
    save(&map);
}

/// The `Cookie` header value to send to `host`, if it has a live token.
pub(crate) fn cookie_for(host: &str) -> Option<String> {
    let map = TOKENS.lock().unwrap_or_else(|p| p.into_inner());
    let e = map.get(&scope(host))?;
    (now().saturating_sub(e.saved_at) < MAX_AGE_SECS).then(|| format!("aws-waf-token={}", e.token))
}

/// Drop `host`'s token: the site challenged a request that carried it.
pub(crate) fn forget(host: &str) {
    let mut map = TOKENS.lock().unwrap_or_else(|p| p.into_inner());
    if map.remove(&scope(host)).is_some() {
        save(&map);
    }
}

/// Drop every token (`wick_session clear`).
pub(crate) fn clear() {
    let mut map = TOKENS.lock().unwrap_or_else(|p| p.into_inner());
    map.clear();
    if let Some(p) = path() {
        let _ = std::fs::remove_file(p);
    }
}

/// True if `body` is an AWS WAF challenge page.
pub(crate) fn is_challenge(body: &str) -> bool {
    body.len() < 200_000 && (body.contains("AwsWafIntegration") || body.contains(".token.awswaf.com/"))
}

/// Only under a real HOME: the /tmp fallback is shared between users.
fn path() -> Option<PathBuf> {
    crate::cef::real_home().map(|h| h.join(".wick").join("aws-waf-tokens.json"))
}

fn load() -> HashMap<String, Entry> {
    let Some(p) = path() else { return HashMap::new() };
    let mut map: HashMap<String, Entry> = std::fs::read_to_string(p)
        .ok()
        .and_then(|d| serde_json::from_str(&d).ok())
        .unwrap_or_default();
    let t = now();
    map.retain(|_, e| valid(&e.token) && t.saturating_sub(e.saved_at) < MAX_AGE_SECS);
    map
}

fn save(map: &HashMap<String, Entry>) {
    let Some(p) = path() else { return };
    let Some(dir) = p.parent() else { return };
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let Ok(data) = serde_json::to_string(map) else { return };
    // Written to a temp file with owner-only permissions, then renamed, so
    // the tokens are never readable by other users, even briefly.
    let tmp = dir.join(format!(".aws-waf-tokens.{}.tmp", std::process::id()));
    let written = {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        opts.open(&tmp).and_then(|mut f| f.write_all(data.as_bytes()))
    };
    if written.is_err() || std::fs::rename(&tmp, &p).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trailer_is_stripped_and_parsed() {
        let mut html = format!("<html>page</html>{TRAILER_START}abc:DEF+/=_-{}", "-->");
        let start = html.rfind(TRAILER_START).unwrap();
        let rest = &html[start + TRAILER_START.len()..];
        assert_eq!(&rest[..rest.find("-->").unwrap()], "abc:DEF+/=_-");
        html.truncate(start);
        assert_eq!(html, "<html>page</html>");
    }

    #[test]
    fn trailer_must_be_at_the_end() {
        let mut html = format!("{TRAILER_START}abc--><p>more page</p>");
        let before = html.clone();
        take_from_render(&mut html, "example.invalid");
        assert_eq!(html, before);
    }

    #[test]
    fn rejects_tokens_that_could_break_a_header() {
        assert!(valid("a66349ec-c72b:EQoAqRbkCQ/+AAAA="));
        assert!(!valid("abc; other=1"));
        assert!(!valid("abc\r\nX-Evil: 1"));
        assert!(!valid(""));
    }

    #[test]
    fn scope_is_the_parent_domain() {
        assert_eq!(scope("www.IMDb.com"), "imdb.com");
        assert_eq!(scope("imdb.com"), "imdb.com");
        assert_eq!(scope("m.imdb.com"), "imdb.com");
    }

    #[test]
    fn detects_the_challenge_page() {
        assert!(is_challenge(r#"<script src="https://x.token.awswaf.com/x/challenge.js"></script>"#));
        assert!(is_challenge("AwsWafIntegration.getToken()"));
        assert!(!is_challenge("<html>IMDb Top 250</html>"));
    }
}
