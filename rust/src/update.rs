//! Tells users, and the agents driving them, when a newer Wick is out.
//!
//! At most once a day a background thread reads the version npm marks
//! `latest` and caches it in `<wick-home>/latest-version`; the notice is
//! built from that cache, so nothing ever waits on the network. Off when
//! telemetry is (`WICK_TELEMETRY=0` or the no-telemetry marker) or when
//! `WICK_NO_UPDATE_CHECK` is set.

use std::path::PathBuf;
use std::time::{Duration, SystemTime};

const LATEST_URL: &str = "https://registry.npmjs.org/wick-mcp/latest";
const CHECK_EVERY: Duration = Duration::from_secs(24 * 3600);
const HTTP_TIMEOUT: Duration = Duration::from_secs(5);

fn cache_path() -> PathBuf {
    crate::analytics::wick_home().join("latest-version")
}

fn disabled() -> bool {
    crate::analytics::is_opted_out() || std::env::var_os("WICK_NO_UPDATE_CHECK").is_some()
}

/// Starts a check in the background unless one ran in the last day.
pub fn refresh_in_background() {
    if disabled() {
        return;
    }
    let path = cache_path();
    let fresh = std::fs::metadata(&path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|age| age < CHECK_EVERY);
    if fresh {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("wick-update-check".into())
        .spawn(move || {
            let Some(v) = fetch_latest() else { return };
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let tmp = path.with_extension("tmp");
            if std::fs::write(&tmp, format!("{v}\n")).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        });
}

fn fetch_latest() -> Option<String> {
    let client = reqwest::blocking::Client::builder().timeout(HTTP_TIMEOUT).build().ok()?;
    let json: serde_json::Value = client.get(LATEST_URL).send().ok()?.error_for_status().ok()?.json().ok()?;
    let v = json.get("version")?.as_str()?.to_string();
    parse(&v).map(|_| v)
}

fn parse(v: &str) -> Option<(u64, u64, u64)> {
    let mut it = v.trim().split('.').map(|p| p.parse::<u64>().ok());
    let t = (it.next()??, it.next()??, it.next()??);
    if it.next().is_some() {
        return None;
    }
    Some(t)
}

fn is_newer(candidate: &str, current: &str) -> bool {
    match (parse(candidate), parse(current)) {
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}

/// How this copy of Wick was installed, as the command that updates it.
fn update_command() -> &'static str {
    if std::env::var_os("WICK_LAUNCHER").is_some() {
        return "npm install -g wick-mcp@latest";
    }
    let exe = std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    if exe.contains("/Cellar/") || exe.contains("/homebrew/") || exe.contains("/linuxbrew/") {
        return "brew upgrade wick";
    }
    "the install steps at https://github.com/wickproject/wick#install"
}

/// One line saying a newer version is out, from the last check's result.
pub fn notice() -> Option<String> {
    if disabled() {
        return None;
    }
    let latest = std::fs::read_to_string(cache_path()).ok()?;
    let latest = latest.trim();
    let current = env!("CARGO_PKG_VERSION");
    if !is_newer(latest, current) {
        return None;
    }
    Some(format!(
        "Wick {latest} is available (this is {current}). Update with {}, then restart the MCP server.",
        update_command()
    ))
}

#[cfg(test)]
mod tests {
    use super::{is_newer, parse};

    #[test]
    fn compares_versions_numerically() {
        assert!(is_newer("0.13.10", "0.13.9"));
        assert!(is_newer("1.0.0", "0.99.99"));
        assert!(!is_newer("0.13.2", "0.13.2"));
        assert!(!is_newer("0.13.1", "0.13.2"));
        assert!(!is_newer("garbage", "0.13.2"));
        assert!(!is_newer("0.14.0-rc1", "0.13.2"));
        assert_eq!(parse("1.2.3.4"), None);
        assert_eq!(parse(" 1.2.3\n"), Some((1, 2, 3)));
    }
}
