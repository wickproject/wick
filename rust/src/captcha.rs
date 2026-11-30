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

/// Get stored cookies for a host (from previous CAPTCHA solves): those set
/// for the host itself or for a domain it is under, as a browser would send
/// them.
pub fn get_cookies(host: &str) -> Vec<Cookie> {
    let host = host.to_ascii_lowercase();
    let jar = COOKIE_JAR.lock().unwrap_or_else(|p| p.into_inner());
    jar.iter()
        .filter(|(domain, _)| host == **domain || host.ends_with(&format!(".{domain}")))
        .flat_map(|(_, cookies)| cookies.iter().cloned())
        .collect()
}

/// Keep a cookie a CAPTCHA solve earned, for `domain` and the hosts under
/// it. Names and values are limited to cookie-safe characters, so a solver
/// response can't inject other headers.
pub fn store_cookie(domain: &str, name: &str, value: &str) {
    let safe = |s: &str, extra: &[u8]| {
        !s.is_empty()
            && s.len() <= 4096
            && s.bytes().all(|b| b.is_ascii_alphanumeric() || extra.contains(&b))
    };
    let domain = domain.trim_start_matches('.').to_ascii_lowercase();
    if !safe(&domain, b".-") || !safe(name, b"_-.") || !safe(value, b"_-.~+/=:%!*") {
        return;
    }
    let mut jar = COOKIE_JAR.lock().unwrap_or_else(|p| p.into_inner());
    let cookies = jar.entry(domain.clone()).or_default();
    cookies.retain(|c| c.name != name);
    cookies.push(Cookie { name: name.to_string(), value: value.to_string(), domain, path: "/".into() });
}

/// Format stored cookies as a Cookie header value.
pub fn cookie_header(host: &str) -> Option<String> {
    let cookies = get_cookies(host);
    if cookies.is_empty() {
        return None;
    }
    // Solver output is external: skip anything that could break the header.
    let ok = |s: &str| !s.is_empty() && !s.bytes().any(|b| b.is_ascii_control() || b == b';' || b == b' ');
    let pairs: Vec<String> = cookies
        .iter()
        .filter(|c| ok(&c.name) && ok(&c.value) && !c.name.contains('='))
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

    // Store cookies for future requests
    if let Some(first) = cookies.first() {
        let domain = first.domain.trim_start_matches('.').to_string();
        COOKIE_JAR
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(domain.to_ascii_lowercase(), cookies.clone());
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
    fn jar_matches_the_domain_and_hosts_under_it_only() {
        store_cookie("jar-test.example", "cf_clearance", "abc");
        assert_eq!(cookie_header("jar-test.example").as_deref(), Some("cf_clearance=abc"));
        assert_eq!(cookie_header("www.jar-test.example").as_deref(), Some("cf_clearance=abc"));
        assert_eq!(cookie_header("evil-jar-test.example"), None);
        assert_eq!(cookie_header("example"), None);
    }

    #[test]
    fn unsafe_values_are_neither_stored_nor_sent() {
        store_cookie("bad-test.example", "x", "a\r\nX-Evil: 1");
        store_cookie("bad-test.example", "y;z", "v");
        assert_eq!(cookie_header("bad-test.example"), None);
        COOKIE_JAR.lock().unwrap().insert(
            "solver-test.example".into(),
            vec![
                Cookie { name: "ok".into(), value: "1".into(), domain: "solver-test.example".into(), path: "/".into() },
                Cookie { name: "bad".into(), value: "a\nb".into(), domain: "solver-test.example".into(), path: "/".into() },
            ],
        );
        assert_eq!(cookie_header("solver-test.example").as_deref(), Some("ok=1"));
    }
}
