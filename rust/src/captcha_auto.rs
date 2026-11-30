//! Automated CAPTCHA solving via CapSolver.
//!
//! Users bring their own CapSolver API key (set `CAPSOLVER_API_KEY` env var
//! or `~/.wick/capsolver-key`). Wick never proxies or subsidizes solves —
//! the user's key goes directly to CapSolver and they pay CapSolver directly.
//!
//! If no key is configured, Wick falls back to the user-in-the-loop
//! `captcha::solve` flow where the user clicks through the CAPTCHA manually.
//!
//! Auto-solved: DataDome, whose solution is a cookie: it goes into the
//! CAPTCHA cookie jar (`captcha::store_cookie`), and the retry sends it.
//! Turnstile, reCAPTCHA and hCaptcha are detected but not sent to CapSolver:
//! their solution is a token each site takes back its own way (a form
//! field, a site-specific endpoint), so a plain retry can't use it and the
//! user would pay for nothing. The interactive solver and the CEF renderer
//! handle those.

use anyhow::{bail, Result};
use serde::Deserialize;
use std::time::Duration;

const CAPSOLVER_API: &str = "https://api.capsolver.com";

/// CapSolver's API, or `WICK_CAPSOLVER_API` (tests point it at a mock).
fn api_base() -> String {
    std::env::var("WICK_CAPSOLVER_API")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| CAPSOLVER_API.to_string())
}

/// Whether CapSolver's solution for `captcha` can be used on a retry.
pub fn auto_solvable(captcha: &CaptchaType) -> bool {
    matches!(captcha, CaptchaType::DataDome { .. })
}
const POLL_INTERVAL: Duration = Duration::from_secs(3);
const MAX_POLLS: usize = 40; // 40 × 3s = 2 minutes max

/// CAPTCHA type detected from page HTML.
#[derive(Debug)]
pub enum CaptchaType {
    Turnstile { site_key: String },
    ReCaptchaV2 { site_key: String },
    HCaptcha { site_key: String },
    DataDome { captcha_url: String },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TaskResponse {
    error_id: u32,
    #[serde(default)]
    error_code: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    task_id: Option<String>,
    #[serde(default)]
    solution: Option<serde_json::Value>,
}

/// Detect CAPTCHA type and extract site key from HTML.
pub fn detect_captcha(html: &str) -> Option<CaptchaType> {
    let lower = html.to_lowercase();

    // Cloudflare Turnstile
    if lower.contains("challenges.cloudflare.com/turnstile")
        || lower.contains("cf-turnstile")
    {
        if let Some(key) = extract_site_key(html, "cf-turnstile") {
            return Some(CaptchaType::Turnstile { site_key: key });
        }
    }

    // reCAPTCHA
    if lower.contains("google.com/recaptcha") || lower.contains("g-recaptcha") {
        if let Some(key) = extract_site_key(html, "g-recaptcha") {
            return Some(CaptchaType::ReCaptchaV2 { site_key: key });
        }
    }

    // hCaptcha
    if lower.contains("hcaptcha.com") || lower.contains("h-captcha") {
        if let Some(key) = extract_site_key(html, "h-captcha") {
            return Some(CaptchaType::HCaptcha { site_key: key });
        }
    }

    // DataDome
    if lower.contains("captcha-delivery.com") || lower.contains("geo.captcha-delivery.com") {
        if let Some(url) = extract_datadome_url(html) {
            return Some(CaptchaType::DataDome { captcha_url: url });
        }
    }

    None
}

/// Load the user's CapSolver API key from env var or config file.
/// Returns None if the user hasn't configured one.
pub fn load_capsolver_key() -> Option<String> {
    if let Ok(key) = std::env::var("CAPSOLVER_API_KEY") {
        if !key.is_empty() {
            return Some(key);
        }
    }
    let home = std::env::var_os("HOME")?;
    let path = std::path::PathBuf::from(home).join(".wick").join("capsolver-key");
    std::fs::read_to_string(&path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Whether auto-CAPTCHA is configured (user has a CapSolver key).
pub fn is_available() -> bool {
    load_capsolver_key().is_some()
}

/// Case-insensitive ASCII substring search. Works on byte offsets of the
/// original string, so slicing the result is always UTF-8 safe.
fn find_case_insensitive(haystack: &str, needle: &str) -> Option<usize> {
    let hb = haystack.as_bytes();
    let nb = needle.as_bytes();
    if nb.is_empty() || nb.len() > hb.len() {
        return None;
    }
    'outer: for i in 0..=hb.len() - nb.len() {
        for (j, &nc) in nb.iter().enumerate() {
            if hb[i + j].to_ascii_lowercase() != nc.to_ascii_lowercase() {
                continue 'outer;
            }
        }
        // Found — but the match must start on a char boundary for slicing.
        if haystack.is_char_boundary(i) {
            return Some(i);
        }
    }
    None
}

/// Extract data-sitekey from a CAPTCHA widget div.
/// Uses byte-level ASCII case-insensitive search on the original string
/// (not a lowercased copy) so offsets are safe to slice on pages
/// containing non-ASCII bytes.
fn extract_site_key(html: &str, class_hint: &str) -> Option<String> {
    let hint_pos = find_case_insensitive(html, class_hint)?;

    // Build a slice window that respects char boundaries.
    let lo = {
        let target = hint_pos.saturating_sub(500);
        let mut i = target;
        while i > 0 && !html.is_char_boundary(i) { i -= 1; }
        i
    };
    let hi = {
        let target = html.len().min(hint_pos + 2000);
        let mut i = target;
        while i < html.len() && !html.is_char_boundary(i) { i += 1; }
        i
    };
    let region = &html[lo..hi];

    if let Some(pos) = region.find("data-sitekey=\"") {
        let start = pos + 14;
        if let Some(end) = region[start..].find('"') {
            let key = &region[start..start + end];
            if !key.is_empty() {
                return Some(key.to_string());
            }
        }
    }

    // turnstile.render({sitekey: '...'})
    if let Some(pos) = region.find("sitekey:") {
        let after = &region[pos + 8..];
        let after = after.trim_start();
        let quote = if after.starts_with('"') { '"' } else { '\'' };
        if after.starts_with(quote) {
            if let Some(end) = after[1..].find(quote) {
                return Some(after[1..1 + end].to_string());
            }
        }
    }

    None
}

/// Solve a CAPTCHA via CapSolver using the user's own API key, and keep
/// the cookie it earns for the page's host. The user pays CapSolver
/// directly — Wick never sees or proxies the key.
pub async fn solve(capsolver_key: &str, page_url: &str, captcha: &CaptchaType) -> Result<()> {
    if !auto_solvable(captcha) {
        bail!("CapSolver's solution for this CAPTCHA type can't be applied on a retry");
    }
    solve_with(&api_base(), capsolver_key, page_url, captcha).await
}

async fn solve_with(api: &str, capsolver_key: &str, page_url: &str, captcha: &CaptchaType) -> Result<()> {
    let host = url::Url::parse(page_url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .ok_or_else(|| anyhow::anyhow!("no host in {page_url}"))?;
    let cookie = solve_task(api, capsolver_key, page_url, captcha).await?;
    let (name, value) =
        parse_set_cookie(&cookie).ok_or_else(|| anyhow::anyhow!("CapSolver returned an unusable cookie"))?;
    // Kept for the page's exact host: the solver's Domain attribute isn't
    // trusted (it could name a public suffix such as `.com`).
    crate::captcha::store_cookie(&host, "/", &name, &value);
    Ok(())
}

/// wick's proxy URL in CapSolver's format, `[socks5:]host:port[:user:pass]`.
/// None for a proxy CapSolver's servers can't reach (loopback, such as an
/// SSH tunnel on localhost, or a private address) or one it can't parse.
fn capsolver_proxy(proxy: &str) -> Option<String> {
    let u = url::Url::parse(proxy).ok()?;
    let prefix = match u.scheme() {
        "socks5" | "socks5h" => "socks5:",
        "http" | "https" => "",
        _ => return None,
    };
    // For a non-special scheme such as socks5, the url crate keeps an IP
    // literal as an opaque domain string, so parse it here.
    let host_str = u.host_str()?.trim_start_matches('[').trim_end_matches(']');
    let reachable = match host_str.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => {
            !(ip.is_loopback() || ip.is_private() || ip.is_link_local() || ip.is_unspecified())
        }
        Ok(std::net::IpAddr::V6(ip)) => match ip.to_ipv4_mapped() {
            Some(v4) => !(v4.is_loopback() || v4.is_private() || v4.is_link_local() || v4.is_unspecified()),
            // Unique local (fc00::/7) and link-local (fe80::/10) aren't
            // reachable from CapSolver's servers either.
            None => !(ip.is_loopback()
                || ip.is_unspecified()
                || (ip.segments()[0] & 0xfe00) == 0xfc00
                || (ip.segments()[0] & 0xffc0) == 0xfe80),
        },
        Err(_) => !host_str.eq_ignore_ascii_case("localhost") && !host_str.ends_with(".local"),
    };
    if !reachable {
        return None;
    }
    // port_or_known_default: an explicit :80 or :443 on an http(s) proxy
    // reads as no port; SOCKS still needs one.
    let mut out = format!("{prefix}{host_str}:{}", u.port_or_known_default()?);
    if !u.username().is_empty() {
        let dec = |s: &str| urlencoding::decode(s).map(|c| c.into_owned()).unwrap_or_else(|_| s.to_string());
        out.push_str(&format!(":{}:{}", dec(u.username()), dec(u.password().unwrap_or(""))));
    }
    Some(out)
}

/// The (name, value) of a DataDome solution cookie,
/// "datadome=VALUE; Max-Age=...; Domain=.site; Path=/; Secure".
fn parse_set_cookie(cookie: &str) -> Option<(String, String)> {
    let (name, value) = cookie.split(';').next()?.trim().split_once('=')?;
    (!name.is_empty() && !value.is_empty()).then(|| (name.to_string(), value.to_string()))
}

async fn solve_task(api: &str, capsolver_key: &str, page_url: &str, captcha: &CaptchaType) -> Result<String> {
    let client = reqwest::Client::new();

    let task = match captcha {
        CaptchaType::Turnstile { site_key } => serde_json::json!({
            "type": "AntiTurnstileTaskProxyLess",
            "websiteURL": page_url,
            "websiteKey": site_key
        }),
        CaptchaType::ReCaptchaV2 { site_key } => serde_json::json!({
            "type": "ReCaptchaV2TaskProxyLess",
            "websiteURL": page_url,
            "websiteKey": site_key
        }),
        CaptchaType::HCaptcha { site_key } => serde_json::json!({
            "type": "HCaptchaTaskProxyLess",
            "websiteURL": page_url,
            "websiteKey": site_key
        }),
        CaptchaType::DataDome { captcha_url } => {
            if captcha_url.contains("t=bv") {
                bail!("DataDome: IP is banned (t=bv). Residential IP required.");
            }
            // DataDome ties its cookie to the user agent and IP, so solve
            // as the client that will retry: wick's own user agent, through
            // the proxy wick uses (if any).
            let proxy = crate::fetch::effective_proxy().unwrap_or_default();
            let mut task = serde_json::json!({
                "type": "DatadomeSliderTask",
                "websiteURL": page_url,
                "captchaUrl": captcha_url,
                "userAgent": crate::engine::chrome_user_agent()
            });
            if let Some(p) = capsolver_proxy(&proxy) {
                task["proxy"] = serde_json::Value::String(p);
            }
            task
        },
    };

    // Create task
    let resp: TaskResponse = client
        .post(format!("{api}/createTask"))
        .json(&serde_json::json!({
            "clientKey": capsolver_key,
            "task": task
        }))
        .send()
        .await?
        .json()
        .await?;

    if resp.error_id != 0 {
        bail!(
            "CapSolver createTask error: {}",
            resp.error_code.unwrap_or_else(|| "unknown".to_string())
        );
    }

    if resp.status.as_deref() == Some("ready") {
        if let Some(token) = extract_token(&resp.solution, captcha) {
            return Ok(token);
        }
    }

    let task_id = resp
        .task_id
        .ok_or_else(|| anyhow::anyhow!("no task_id in response"))?;

    for _ in 0..MAX_POLLS {
        tokio::time::sleep(POLL_INTERVAL).await;

        let result: TaskResponse = client
            .post(format!("{api}/getTaskResult"))
            .json(&serde_json::json!({
                "clientKey": capsolver_key,
                "taskId": task_id
            }))
            .send()
            .await?
            .json()
            .await?;

        if result.error_id != 0 {
            bail!(
                "CapSolver solve error: {}",
                result.error_code.unwrap_or_else(|| "unknown".to_string())
            );
        }

        match result.status.as_deref() {
            Some("ready") => {
                if let Some(token) = extract_token(&result.solution, captcha) {
                    return Ok(token);
                }
                bail!("CapSolver returned ready but no token");
            }
            Some("processing") => continue,
            other => bail!("unexpected status: {:?}", other),
        }
    }

    bail!("CapSolver solve timed out after {} polls", MAX_POLLS)
}

fn extract_datadome_url(html: &str) -> Option<String> {
    let marker = "captcha-delivery.com";
    let pos = html.find(marker)?;
    let before = &html[..pos];
    let src_start = before.rfind("src=\"")? + 5;
    let after = &html[src_start..];
    let src_end = after.find('"')?;
    let url = &after[..src_end];
    Some(url.replace("&amp;", "&"))
}

fn extract_token(solution: &Option<serde_json::Value>, captcha: &CaptchaType) -> Option<String> {
    let sol = solution.as_ref()?;
    match captcha {
        CaptchaType::ReCaptchaV2 { .. } => {
            sol.get("gRecaptchaResponse")?.as_str().map(|s| s.to_string())
        }
        CaptchaType::Turnstile { .. } | CaptchaType::HCaptcha { .. } => {
            sol.get("token")?.as_str().map(|s| s.to_string())
        }
        CaptchaType::DataDome { .. } => {
            sol.get("cookie")?.as_str().map(|s| s.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_datadome_solution_cookie() {
        let c = "datadome=AbC~123_x; Max-Age=31536000; Domain=.example.com; Path=/; Secure; SameSite=Lax";
        assert_eq!(parse_set_cookie(c), Some(("datadome".into(), "AbC~123_x".into())));
        assert_eq!(parse_set_cookie("noequals; Path=/"), None);
    }

    #[test]
    fn proxies_use_capsolvers_format_and_skip_unreachable_ones() {
        assert_eq!(capsolver_proxy("socks5://user:p%40ss@203.0.113.5:1080").as_deref(), Some("socks5:203.0.113.5:1080:user:p@ss"));
        assert_eq!(capsolver_proxy("http://proxy.example.com:8080").as_deref(), Some("proxy.example.com:8080"));
        assert_eq!(capsolver_proxy("http://proxy.example.com:80").as_deref(), Some("proxy.example.com:80"));
        assert_eq!(capsolver_proxy("https://proxy.example.com").as_deref(), Some("proxy.example.com:443"));
        assert_eq!(capsolver_proxy("socks5://localhost:1080"), None);
        assert_eq!(capsolver_proxy("socks5://127.0.0.1:1080"), None);
        assert_eq!(capsolver_proxy("socks5://192.168.1.10:1080"), None);
        assert_eq!(capsolver_proxy("socks5://[::1]:1080"), None);
        assert_eq!(capsolver_proxy("socks5://[fe80::1]:1080"), None);
        assert_eq!(capsolver_proxy("socks5://[::ffff:192.168.1.10]:1080"), None);
        assert_eq!(capsolver_proxy("socks5://[2001:db8::5]:1080").as_deref(), Some("socks5:2001:db8::5:1080"));
        assert_eq!(capsolver_proxy("socks5://proxy.example.com"), None);
        assert_eq!(capsolver_proxy(""), None);
    }

    #[test]
    fn only_datadome_is_sent_to_capsolver() {
        assert!(auto_solvable(&CaptchaType::DataDome { captcha_url: "x".into() }));
        assert!(!auto_solvable(&CaptchaType::Turnstile { site_key: "k".into() }));
        assert!(!auto_solvable(&CaptchaType::ReCaptchaV2 { site_key: "k".into() }));
        assert!(!auto_solvable(&CaptchaType::HCaptcha { site_key: "k".into() }));
    }

    /// End to end against a mock CapSolver: the solution cookie lands in
    /// the CAPTCHA jar for the page's exact host.
    #[tokio::test]
    async fn solve_stores_the_datadome_cookie() {
        use axum::{routing::post, Json, Router};
        let app = Router::new().route(
            "/createTask",
            post(|| async {
                Json(serde_json::json!({
                    "errorId": 0, "status": "ready", "taskId": "t1",
                    "solution": {"cookie": "datadome=mockvalue123; Max-Age=3600; Domain=.dd-test.example; Path=/; Secure"}
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let captcha = CaptchaType::DataDome { captcha_url: "https://geo.captcha-delivery.com/captcha/?t=fe".into() };
        solve_with(&format!("http://{addr}"), "test-key", "https://www.dd-test.example/item/1", &captcha)
            .await
            .unwrap();

        // Kept for the exact host, despite the cookie's Domain=.dd-test.example.
        assert_eq!(
            crate::captcha::cookie_header("www.dd-test.example", "/").as_deref(),
            Some("datadome=mockvalue123")
        );
        assert_eq!(crate::captcha::cookie_header("dd-test.example", "/"), None);
        assert_eq!(crate::captcha::cookie_header("other.example", "/"), None);
    }

    #[tokio::test]
    async fn token_captchas_never_reach_capsolver() {
        let err = solve("k", "https://x.example/", &CaptchaType::Turnstile { site_key: "s".into() }).await;
        assert!(err.is_err());
    }
}
