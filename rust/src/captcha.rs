use anyhow::{bail, Result};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;
use tokio::process::Command;

const CAPTCHA_TIMEOUT: Duration = Duration::from_secs(120); // 2 minutes to solve

/// Cookies stored per domain after CAPTCHA solving.
static COOKIE_JAR: std::sync::LazyLock<Mutex<HashMap<String, Vec<Cookie>>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
pub struct Cookie {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub path: String,
}

/// Get stored cookies for a host (from previous CAPTCHA solves). Cookies
/// are kept per exact host: without a public-suffix list, a parent domain
/// can't be told apart from a suffix shared by unrelated sites.
pub fn get_cookies(host: &str) -> Vec<Cookie> {
    let jar = COOKIE_JAR.lock().unwrap_or_else(|p| p.into_inner());
    jar.get(&host.to_ascii_lowercase()).cloned().unwrap_or_default()
}

/// Keep a cookie a CAPTCHA solve earned, for exactly `host` and the paths
/// under `path` (RFC 6265 path-match). A cookie with the same name and
/// path replaces the old one. Names and values are limited to cookie-safe
/// characters, so a solver response can't inject other headers.
pub fn store_cookie(host: &str, path: &str, name: &str, value: &str) {
    // RFC 6265: a name is a token, a value is cookie-octets (printable
    // ASCII except space, `"`, `,`, `;` and `\`, and may be empty).
    let token = |b: u8| b.is_ascii_graphic() && !b"()<>@,;:\\\"/[]?={}".contains(&b);
    let octet = |b: u8| b.is_ascii_graphic() && !b"\",;\\".contains(&b);
    // A value may also be cookie-octets wrapped in double quotes.
    let unquoted = value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or(value);
    // aws-waf-token lives in waf_token's store; sending it from here too
    // would put a stale copy next to the fresh one.
    if name == "aws-waf-token" {
        return;
    }
    let domain = host.trim_start_matches('.').to_ascii_lowercase();
    let host_ok = !domain.is_empty() && domain.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
    if !host_ok
        || name.is_empty()
        || !name.bytes().all(token)
        || value.len() > 8192
        || !unquoted.bytes().all(octet)
    {
        return;
    }
    let path = if path.starts_with('/') && !path.bytes().any(|b| b.is_ascii_control() || b == b';') {
        path.to_string()
    } else {
        "/".to_string()
    };
    let mut jar = COOKIE_JAR.lock().unwrap_or_else(|p| p.into_inner());
    let cookies = jar.entry(domain.clone()).or_default();
    cookies.retain(|c| !(c.name == name && c.path == path));
    cookies.push(Cookie { name: name.to_string(), value: value.to_string(), domain, path });
}

/// Forget every CAPTCHA cookie (`wick_session clear`).
pub fn clear_cookies() {
    COOKIE_JAR.lock().unwrap_or_else(|p| p.into_inner()).clear();
}

/// Whether any CAPTCHA cookie is kept for `host`.
pub fn has_cookies(host: &str) -> bool {
    let jar = COOKIE_JAR.lock().unwrap_or_else(|p| p.into_inner());
    jar.get(&host.to_ascii_lowercase()).is_some_and(|c| !c.is_empty())
}

/// RFC 6265 path-match: `/shop` covers `/shop` and `/shop/cart`, not
/// `/shopping`.
fn path_matches(cookie_path: &str, request_path: &str) -> bool {
    request_path == cookie_path
        || (request_path.starts_with(cookie_path)
            && (cookie_path.ends_with('/') || request_path[cookie_path.len()..].starts_with('/')))
}

/// Format stored cookies as a Cookie header value.
pub fn cookie_header(host: &str, path: &str) -> Option<String> {
    let path = if path.is_empty() { "/" } else { path };
    let mut cookies: Vec<Cookie> = get_cookies(host).into_iter().filter(|c| path_matches(&c.path, path)).collect();
    // Longer paths first, as browsers send them.
    cookies.sort_by(|a, b| b.path.len().cmp(&a.path.len()));
    if cookies.is_empty() {
        return None;
    }
    // Solver output is external: skip anything that could break the header.
    let ok = |s: &str| !s.bytes().any(|b| b.is_ascii_control() || b == b';' || b == b' ');
    let pairs: Vec<String> = cookies
        .iter()
        .filter(|c| !c.name.is_empty() && ok(&c.name) && ok(&c.value) && !c.name.contains('='))
        .map(|c| format!("{}={}", c.name, c.value))
        .collect();
    (!pairs.is_empty()).then(|| pairs.join("; "))
}

/// Launch the CAPTCHA solver UI and wait for the user to solve it.
/// Returns the cookies set after solving.
pub async fn solve(url: &str) -> Result<Vec<Cookie>> {
    let solver_path = find_solver()?;

    let result = tokio::time::timeout(CAPTCHA_TIMEOUT, async {
        let output = Command::new(&solver_path)
            .arg(url)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .output()
            .await
            .map_err(|e| anyhow::anyhow!("failed to start wick-captcha: {}", e))?;

        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if stdout.is_empty() {
            bail!("CAPTCHA solver returned no cookies (user may have closed the window)");
        }

        let cookies: Vec<Cookie> = serde_json::from_str(&stdout)
            .map_err(|e| anyhow::anyhow!("failed to parse cookies from solver: {}", e))?;

        Ok(cookies)
    })
    .await
    .map_err(|_| anyhow::anyhow!("CAPTCHA solving timed out after 2 minutes"))?;

    let cookies = result?;

    // Keep the cookies set for the page's own host (or a domain it is
    // under), for that host: third-party cookies from CAPTCHA iframes
    // (google.com, hcaptcha.com) mustn't be sent to other sites.
    if let Some(host) = url::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_ascii_lowercase)) {
        for c in &cookies {
            let d = c.domain.trim_start_matches('.').to_ascii_lowercase();
            if host == d || host.ends_with(&format!(".{d}")) {
                if c.name == "aws-waf-token" {
                    // One source for this cookie: the AWS WAF token store,
                    // which also drops it when the site challenges again.
                    // It takes a file lock, so off the async worker.
                    let (h, v) = (host.clone(), c.value.clone());
                    let _ = tokio::task::spawn_blocking(move || crate::waf_token::store_solved(&h, &v)).await;
                } else {
                    store_cookie(&host, &c.path, &c.name, &c.value);
                }
            }
        }
    }

    Ok(cookies)
}

/// Check if the CAPTCHA solver binary is available.
pub fn is_available() -> bool {
    find_solver().is_ok()
}

fn find_solver() -> Result<PathBuf> {
    let locations = [
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("wick-captcha"))),
        std::env::var_os("HOME")
            .map(|h| PathBuf::from(h).join(".wick").join("bin").join("wick-captcha")),
    ];

    for loc in locations.iter().flatten() {
        if loc.exists() {
            return Ok(loc.clone());
        }
    }

    bail!("wick-captcha not found. Place it next to the wick binary.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jar_is_per_exact_host() {
        store_cookie("jar-test.example", "/", "cf_clearance", "abc");
        assert_eq!(cookie_header("JAR-test.example", "/").as_deref(), Some("cf_clearance=abc"));
        assert_eq!(cookie_header("www.jar-test.example", "/"), None);
        assert_eq!(cookie_header("evil-jar-test.example", "/"), None);
        assert_eq!(cookie_header("example", "/"), None);
    }

    #[test]
    fn cookies_keep_their_paths() {
        store_cookie("path-test.example", "/shop", "sid", "s1");
        store_cookie("path-test.example", "/forum", "sid", "f1");
        store_cookie("path-test.example", "/", "dd", "x");
        assert_eq!(cookie_header("path-test.example", "/shop/cart").as_deref(), Some("sid=s1; dd=x"));
        assert_eq!(cookie_header("path-test.example", "/forum").as_deref(), Some("sid=f1; dd=x"));
        assert_eq!(cookie_header("path-test.example", "/shopping").as_deref(), Some("dd=x"));
        store_cookie("path-test.example", "/shop", "sid", "s2");
        assert_eq!(cookie_header("path-test.example", "/shop").as_deref(), Some("sid=s2; dd=x"));
    }

    #[test]
    fn an_empty_value_is_a_real_cookie() {
        // RFC 6265 allows it; the solver only hands over live cookies.
        store_cookie("empty-test.example", "/", "flag", "");
        assert_eq!(cookie_header("empty-test.example", "/").as_deref(), Some("flag="));
        store_cookie("empty-test.example", "/", "flag", "1");
        assert_eq!(cookie_header("empty-test.example", "/").as_deref(), Some("flag=1"));
    }

    #[test]
    fn a_quoted_value_is_kept() {
        store_cookie("quote-test.example", "/", "q", "\"abc\"");
        assert_eq!(cookie_header("quote-test.example", "/").as_deref(), Some("q=\"abc\""));
        store_cookie("quote-test.example", "/", "bad", "\"a\"b\"");
        assert_eq!(cookie_header("quote-test.example", "/").as_deref(), Some("q=\"abc\""));
    }

    #[test]
    fn the_jar_never_holds_aws_waf_token() {
        store_cookie("waf-jar.example", "/", "aws-waf-token", "abc:def");
        assert!(!has_cookies("waf-jar.example"));
    }

    #[test]
    fn unsafe_values_are_neither_stored_nor_sent() {
        store_cookie("bad-test.example", "/", "x", "a\r\nX-Evil: 1");
        store_cookie("bad-test.example", "/", "y;z", "v");
        assert_eq!(cookie_header("bad-test.example", "/"), None);
        COOKIE_JAR.lock().unwrap().insert(
            "solver-test.example".into(),
            vec![
                Cookie { name: "ok".into(), value: "1".into(), domain: "solver-test.example".into(), path: "/".into() },
                Cookie { name: "bad".into(), value: "a\nb".into(), domain: "solver-test.example".into(), path: "/".into() },
            ],
        );
        assert_eq!(cookie_header("solver-test.example", "/").as_deref(), Some("ok=1"));
    }
}
