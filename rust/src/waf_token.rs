//! Reuse of AWS WAF challenge tokens.
//!
//! An AWS WAF "challenge" (IMDb, Amazon, wowhead...) answers any request
//! without a valid `aws-waf-token` cookie with an HTTP 202 page whose
//! script solves a proof of work and sets the cookie. Cronet can't run that
//! script, so the first fetch of such a site needs the CEF renderer. The
//! token it earns works from any client on the same machine until it
//! expires, so later fetches send it over Cronet: about 1 s instead of a
//! 7 s render.
//!
//! The renderer (since protocol v4-waf-token) appends the token and the host of
//! the page it ended on to its DOM dump as
//! `<!--wick-aws-waf-token:TOKEN@HOST-->`; `cef.rs` strips it and calls
//! [`take_from_render`]. `engine.rs` sends the cookie on Cronet requests to
//! that exact host, over https only, and calls [`forget`] when the site
//! challenges anyway. Builds without Cronet don't send tokens.
//!
//! The tokens live in one file shared by every wick process (an MCP server,
//! the CLI), read and written under a lock so none overwrites another's.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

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

/// Tokens are kept per exact host. AWS WAF can set the cookie on a parent
/// domain, but without a public-suffix list a parent can't be told apart
/// from a suffix shared by unrelated sites (`co.uk`, `github.io`).
fn key(host: &str) -> String {
    host.trim_end_matches('.').to_ascii_lowercase()
}

/// Only characters seen in AWS WAF tokens (base64 and UUID parts joined by
/// `:`), so a token can't smuggle anything into a Cookie header.
fn valid_token(token: &str) -> bool {
    (1..=4096).contains(&token.len())
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b':' | b'-' | b'_'))
}

fn valid_host(host: &str) -> bool {
    (1..=253).contains(&host.len())
        && host.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
}

/// Remove the renderer's token trailer from `html` and keep the token for
/// the host the rendered page ended on (`requested_host` if an older
/// trailer names none). A dump without a trailer (an older renderer, or a
/// site without AWS WAF) is left as it is.
pub(crate) fn take_from_render(html: &mut String, requested_host: &str) {
    let parsed = parse_trailer(html, requested_host);
    // Only Cronet builds send tokens (see engine.rs), so only they keep one.
    if !cfg!(feature = "cronet") {
        return;
    }
    if let Some((host, token)) = parsed {
        keep(&host, &token, requested_host);
    }
}

/// Keep the `aws-waf-token` cookie a Chrome render (chrome.rs) ended with,
/// for the host its page ended on. Read from the browser's cookie store, so
/// unlike a CEF trailer the page can't forge it; the host must still be the
/// requested one or its `www.` twin.
pub(crate) fn keep_from_browser(final_host: &str, token: &str, requested_host: &str) {
    if cfg!(feature = "cronet")
        && valid_token(token)
        && valid_host(final_host)
        && trusted_host(final_host, requested_host)
    {
        keep(final_host, token, requested_host);
    }
}

fn keep(host: &str, token: &str, requested_host: &str) {
    if store(host, token) {
        let mut earned = EARNED.lock().unwrap_or_else(|p| p.into_inner());
        earned.retain(|_, t| t.elapsed() < Duration::from_secs(60));
        earned.insert(key(requested_host), Instant::now());
    }
}

/// Hosts whose render just saved a token (under the host the page ended
/// on), for [`render_earned_token`].
static EARNED: std::sync::LazyLock<Mutex<HashMap<String, Instant>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// Whether a render requested for `host` saved a token in the last
/// minute. After a render, a fetch uses it to decide whether Cronet can get
/// the host's next page. It isn't consumed, so concurrent fetches of one
/// host can't take it from each other.
pub(crate) fn render_earned_token(host: &str) -> bool {
    let earned = EARNED.lock().unwrap_or_else(|p| p.into_inner());
    earned.get(&key(host)).is_some_and(|t| t.elapsed() < Duration::from_secs(60))
}

/// The trailer's host must be the one requested or its `www.` twin (the
/// redirect sites like imdb.com make). The trailer comes from page-visible
/// console output, which a page could forge to name any host.
fn trusted_host(trailer_host: &str, requested_host: &str) -> bool {
    let (t, r) = (key(trailer_host), key(requested_host));
    t == r || t.strip_prefix("www.") == Some(r.as_str()) || r.strip_prefix("www.") == Some(t.as_str())
}

/// Strip the trailer from `html` and return the (host, token) it names, if
/// both are valid.
fn parse_trailer(html: &mut String, requested_host: &str) -> Option<(String, String)> {
    let start = html.rfind(TRAILER_START)?;
    let rest = &html[start + TRAILER_START.len()..];
    let end = rest.find("-->")?;
    // Only a trailer at the very end is the renderer's; one earlier in the
    // page is the site's own text.
    // The same four whitespace characters the renderers' own check skips:
    // a wider trim (Unicode spaces) would accept a trailer they let pass
    // because it wasn't at the end.
    if !rest[end + 3..].trim_matches(&[' ', '\n', '\r', '\t'][..]).is_empty() {
        return None;
    }
    let body = rest[..end].to_string();
    html.truncate(start);
    let (token, host) = body.rsplit_once('@').unwrap_or((body.as_str(), requested_host));
    (valid_token(token) && valid_host(host) && trusted_host(host, requested_host))
        .then(|| (host.to_string(), token.to_string()))
}

/// Save `token` for `host`. Returns whether it is saved (false without a
/// real HOME, or if the file can't be written).
/// Keep an `aws-waf-token` a CAPTCHA solve earned for `host`, so this
/// store stays the only source of that cookie. Returns whether it was kept.
pub(crate) fn store_solved(host: &str, token: &str) -> bool {
    cfg!(feature = "cronet") && valid_token(token) && valid_host(host) && store(host, token)
}

fn store(host: &str, token: &str) -> bool {
    let mut saved = false;
    with_tokens(|map| {
        let k = key(host);
        saved = true;
        if map.get(&k).is_some_and(|e| e.token == token) {
            return false;
        }
        map.insert(k, Entry { token: token.to_string(), saved_at: now() });
        true
    });
    saved && token_for(host).as_deref() == Some(token)
}

/// The last read of the token file, reused while the file is unchanged:
/// `token_for` runs on every https request. Every write renames a new file
/// into place, so the inode changes even when the mtime doesn't.
type Stamp = (SystemTime, u64);
static CACHE: std::sync::LazyLock<Mutex<Option<(Stamp, HashMap<String, Entry>)>>> =
    std::sync::LazyLock::new(|| Mutex::new(None));

fn stamp(m: &std::fs::Metadata) -> Option<Stamp> {
    #[cfg(unix)]
    let ino = std::os::unix::fs::MetadataExt::ino(m);
    #[cfg(not(unix))]
    let ino = m.len();
    Some((m.modified().ok()?, ino))
}

/// The live token for `host`, if there is one. Always none without Cronet.
pub(crate) fn token_for(host: &str) -> Option<String> {
    if !cfg!(feature = "cronet") {
        return None;
    }
    let p = path()?;
    let st = stamp(&std::fs::metadata(&p).ok()?)?;
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if cache.as_ref().is_none_or(|(s, _)| *s != st) {
        *cache = Some((st, read(&p)));
    }
    let e = cache.as_ref()?.1.get(&key(host))?;
    (valid_token(&e.token) && now().saturating_sub(e.saved_at) < MAX_AGE_SECS).then(|| e.token.clone())
}

#[cfg_attr(not(feature = "cronet"), allow(dead_code))]
/// Drop `host`'s token if it is still `token`: the site challenged a
/// request that carried it. A newer token another fetch saved meanwhile is
/// kept.
pub(crate) fn forget(host: &str, token: &str) {
    with_tokens(|map| {
        let k = key(host);
        if map.get(&k).is_some_and(|e| e.token == token) {
            map.remove(&k);
            return true;
        }
        false
    });
}

/// Drop every token (`wick_session clear`). The CEF renderer's own cookie
/// store keeps its copy, which is the renderer's session, not Wick's.
pub(crate) fn clear() {
    with_tokens(|map| {
        let changed = !map.is_empty();
        map.clear();
        changed
    });
}

/// True if a response is an AWS WAF challenge: the challenge status (202,
/// or 405 for its CAPTCHA) and the challenge script. Ordinary pages can
/// load AWS WAF's SDK too, so the script alone isn't enough.
pub(crate) fn is_challenge(status: u16, body: &[u8]) -> bool {
    fn has(body: &[u8], needle: &[u8]) -> bool {
        body.windows(needle.len()).any(|w| w == needle)
    }
    matches!(status, 202 | 405)
        && body.len() < 200_000
        && (has(body, b"AwsWafIntegration") || has(body, b".token.awswaf.com/"))
}

/// Only under a real HOME: the /tmp fallback is shared between users.
fn path() -> Option<PathBuf> {
    crate::cef::real_home().map(|h| h.join(".wick").join("aws-waf-tokens.json"))
}

fn read(p: &PathBuf) -> HashMap<String, Entry> {
    std::fs::read_to_string(p)
        .ok()
        .and_then(|d| serde_json::from_str(&d).ok())
        .unwrap_or_default()
}

/// Read-modify-write the token file under an exclusive lock. `f` returns
/// whether it changed the map.
fn with_tokens(f: impl FnOnce(&mut HashMap<String, Entry>) -> bool) {
    let Some(p) = path() else { return };
    let Some(dir) = p.parent() else { return };
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let Ok(lock) = std::fs::File::create(dir.join("aws-waf-tokens.lock")) else { return };
    if lock.lock().is_err() {
        return;
    }
    let mut map = read(&p);
    let t = now();
    let before = map.len();
    map.retain(|_, e| valid_token(&e.token) && t.saturating_sub(e.saved_at) < MAX_AGE_SECS);
    if f(&mut map) || map.len() != before {
        write(&p, &map);
        *CACHE.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

fn write(p: &PathBuf, map: &HashMap<String, Entry>) {
    let Some(dir) = p.parent() else { return };
    if map.is_empty() {
        let _ = std::fs::remove_file(p);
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
    if written.is_err() || std::fs::rename(&tmp, p).is_err() {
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
    fn trailer_names_the_final_host() {
        let mut html = format!("<html>page</html>{TRAILER_START}ab12:CD/+=@www.imdb.com-->");
        assert_eq!(
            parse_trailer(&mut html, "imdb.com"),
            Some(("www.imdb.com".into(), "ab12:CD/+=".into()))
        );
        assert_eq!(html, "<html>page</html>");
    }

    #[test]
    fn trailer_without_host_uses_the_requested_one() {
        let mut html = format!("<p>x</p>{TRAILER_START}ab12-->\n");
        assert_eq!(parse_trailer(&mut html, "imdb.com"), Some(("imdb.com".into(), "ab12".into())));
        assert_eq!(html, "<p>x</p>");
    }

    #[test]
    fn invalid_trailer_is_stripped_but_not_kept() {
        let mut html = format!("<p>x</p>{TRAILER_START}ab12@evil/host-->");
        assert_eq!(parse_trailer(&mut html, "imdb.com"), None);
        assert_eq!(html, "<p>x</p>");
    }

    #[test]
    fn trailer_cannot_name_an_unrelated_host() {
        let mut html = format!("<p>x</p>{TRAILER_START}ab12@www.amazon.com-->");
        assert_eq!(parse_trailer(&mut html, "evil.example"), None);
        assert_eq!(html, "<p>x</p>");
        let mut html = format!("<p>x</p>{TRAILER_START}ab12@imdb.com-->");
        assert_eq!(parse_trailer(&mut html, "www.imdb.com"), Some(("imdb.com".into(), "ab12".into())));
    }

    #[test]
    fn unicode_whitespace_after_the_trailer_is_not_the_end() {
        let mut html = format!("<p>x</p>{TRAILER_START}ab12@www.imdb.com-->\u{00A0}");
        let before = html.clone();
        assert_eq!(parse_trailer(&mut html, "www.imdb.com"), None);
        assert_eq!(html, before);
    }

    #[test]
    fn trailer_must_be_at_the_end() {
        let mut html = format!("{TRAILER_START}abc@example.invalid--><p>more page</p>");
        let before = html.clone();
        take_from_render(&mut html, "example.invalid");
        assert_eq!(html, before);
    }

    #[test]
    fn rejects_tokens_and_hosts_that_could_break_a_header() {
        assert!(valid_token("a66349ec-c72b:EQoAqRbkCQ/+AAAA="));
        assert!(!valid_token("abc; other=1"));
        assert!(!valid_token("abc\r\nX-Evil: 1"));
        assert!(!valid_token(""));
        assert!(valid_host("www.imdb.com"));
        assert!(!valid_host("imdb.com/x"));
        assert!(!valid_host(""));
    }

    #[test]
    fn keys_are_exact_hosts() {
        assert_eq!(key("www.IMDb.com"), "www.imdb.com");
        assert_eq!(key("imdb.com."), "imdb.com");
        assert_ne!(key("amazon.co.uk"), key("bbc.co.uk"));
    }

    #[test]
    fn detects_only_the_challenge() {
        let page = r#"<script src="https://x.token.awswaf.com/x/challenge.js"></script>"#;
        assert!(is_challenge(202, page.as_bytes()));
        assert!(is_challenge(405, b"AwsWafIntegration.getToken()"));
        // A normal page that loads the AWS WAF SDK.
        assert!(!is_challenge(200, page.as_bytes()));
        assert!(!is_challenge(202, b"<html>IMDb Top 250</html>"));
    }
}
