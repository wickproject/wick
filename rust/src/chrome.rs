//! Rendering with the user's installed Google Chrome (or Chromium), driven
//! over the DevTools protocol, as an alternative to the CEF renderer.
//!
//! Chrome runs headless with its own profile (`~/.wick/chrome-profile`),
//! never the user's: Chrome doesn't allow remote control of the default
//! profile, and Wick shouldn't see the user's own sign-ins. The DevTools
//! connection is a pipe (`--remote-debugging-pipe`), not a port, so no other
//! local process can attach to the browser and read its cookies.

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

/// How long a render may take, from navigation to the DOM dump.
const RENDER_TIMEOUT: Duration = Duration::from_secs(45);
/// One DevTools command.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

/// The installed Chrome to use: `WICK_CHROME_PATH`, else Google Chrome or
/// Chromium where they're usually installed.
pub fn find() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("WICK_CHROME_PATH").map(PathBuf::from) {
        return p.is_file().then_some(p);
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut candidates: Vec<PathBuf> = Vec::new();
    if cfg!(target_os = "macos") {
        for app in ["Google Chrome", "Chromium"] {
            let rel = format!("Applications/{app}.app/Contents/MacOS/{app}");
            candidates.push(PathBuf::from("/").join(&rel));
            if let Some(h) = &home {
                candidates.push(h.join(&rel));
            }
        }
    } else {
        let path = std::env::var_os("PATH").unwrap_or_default();
        for name in ["google-chrome-stable", "google-chrome", "chromium", "chromium-browser"] {
            candidates.extend(std::env::split_paths(&path).map(|d| d.join(name)));
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}

pub fn is_available() -> bool {
    find().is_some()
}

/// The running browser, started on first use and kept for later renders
/// (its profile keeps cookies such as Cloudflare clearance between them).
static BROWSER: std::sync::LazyLock<tokio::sync::Mutex<Option<Arc<Browser>>>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(None));

struct Browser {
    child: Mutex<Child>,
    /// Commands for the writer thread, so a write to a pipe Chrome has
    /// stopped reading blocks that thread rather than a runtime worker.
    writer: std::sync::mpsc::Sender<Vec<u8>>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>>,
    next_id: AtomicU64,
    /// The user agent and client-hint metadata of a regular (not headless)
    /// Chrome of the same version, set on every tab.
    ua_override: Value,
}

impl Drop for Browser {
    fn drop(&mut self) {
        if let Ok(mut c) = self.child.lock() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Browser {
    fn alive(&self) -> bool {
        self.child.lock().map(|mut c| matches!(c.try_wait(), Ok(None))).unwrap_or(false)
    }

    /// Send a command (to a tab when `session` is set) and wait for its
    /// result.
    async fn call(&self, session: Option<&str>, method: &str, params: Value) -> Result<Value> {
        self.call_within(session, method, params, COMMAND_TIMEOUT).await
    }

    async fn call_within(
        &self,
        session: Option<&str>,
        method: &str,
        params: Value,
        limit: Duration,
    ) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut msg = json!({ "id": id, "method": method, "params": params });
        if let Some(s) = session {
            msg["sessionId"] = json!(s);
        }
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap_or_else(|p| p.into_inner()).insert(id, tx);
        let mut bytes = serde_json::to_vec(&msg)?;
        bytes.push(0);
        if self.writer.send(bytes).is_err() {
            self.pending.lock().unwrap_or_else(|p| p.into_inner()).remove(&id);
            bail!("Chrome closed its DevTools pipe");
        }
        let reply = match tokio::time::timeout(limit, rx).await {
            Ok(Ok(v)) => v,
            Ok(Err(_)) => bail!("Chrome exited"),
            Err(_) => {
                self.pending.lock().unwrap_or_else(|p| p.into_inner()).remove(&id);
                bail!("Chrome didn't answer {method}");
            }
        };
        if let Some(e) = reply.get("error") {
            bail!("{method}: {}", e.get("message").and_then(Value::as_str).unwrap_or("error"));
        }
        Ok(reply.get("result").cloned().unwrap_or(Value::Null))
    }
}

async fn browser() -> Result<Arc<Browser>> {
    let mut slot = BROWSER.lock().await;
    if let Some(b) = slot.as_ref().filter(|b| b.alive()) {
        return Ok(b.clone());
    }
    *slot = None;
    let b = Arc::new(launch().await?);
    *slot = Some(b.clone());
    Ok(b)
}

/// `~/.wick/chrome-profile`, where Chrome keeps its cookies between runs.
pub fn profile_dir() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").ok_or_else(|| anyhow!("no HOME"))?;
    Ok(PathBuf::from(home).join(".wick").join("chrome-profile"))
}

/// The profile this process's Chrome uses, chosen once. Chrome runs one
/// browser per profile, so `~/.wick/chrome-profile` goes to the first Wick
/// process to lock it (the lock lasts as long as the process), and any
/// other (a second MCP server, a `wick fetch` beside it) gets a profile of
/// its own, `~/.wick/chrome-profiles/<pid>`, without the saved cookies. (In
/// the user's home, not a shared temp directory another user could plant a
/// profile in.)
fn claimed_profile() -> Result<PathBuf> {
    static CLAIM: std::sync::OnceLock<Option<(PathBuf, Option<std::fs::File>)>> =
        std::sync::OnceLock::new();
    let claim = CLAIM.get_or_init(|| {
        let shared = profile_dir().ok()?;
        let lock_path = shared.with_extension("lock");
        std::fs::create_dir_all(shared.parent()?).ok()?;
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .ok();
        let locked = lock.as_ref().is_some_and(|f| {
            use std::os::fd::AsRawFd;
            // SAFETY: flock on a file descriptor this process owns.
            unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
        });
        Some(if locked {
            (shared, lock)
        } else {
            let own = shared.with_file_name("chrome-profiles");
            remove_stale_profiles(&own);
            (own.join(std::process::id().to_string()), None)
        })
    });
    claim.as_ref().map(|(p, _)| p.clone()).ok_or_else(|| anyhow!("no HOME"))
}

/// Delete the profiles in `dir` (named by process id) of Wick processes that
/// have exited.
fn remove_stale_profiles(dir: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|p| p.parse::<libc::pid_t>().ok()) else {
            continue;
        };
        // SAFETY: signal 0 only checks whether the process exists.
        let alive = unsafe { libc::kill(pid, 0) == 0 }
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
        if !alive {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// Forget the browser's cookies and site data (`wick_session` clear): stop
/// the running Chrome and delete its profile. An error while a render is
/// using Chrome, which would keep the old session.
pub fn clear() -> Result<()> {
    let busy = || anyhow!("Chrome is rendering a page; its cookies weren't cleared, try again");
    let mut slot = BROWSER.try_lock().map_err(|_| busy())?;
    if slot.as_ref().is_some_and(|b| Arc::strong_count(b) > 1) {
        return Err(busy());
    }
    *slot = None; // Dropping the browser stops Chrome.
    if let Ok(p) = claimed_profile() {
        if p.exists() {
            std::fs::remove_dir_all(&p)
                .with_context(|| format!("deleting Chrome's profile {}", p.display()))?;
        }
    }
    Ok(())
}

async fn launch() -> Result<Browser> {
    let exe = find().ok_or_else(|| anyhow!("Google Chrome isn't installed"))?;
    let profile = claimed_profile()?;
    std::fs::create_dir_all(&profile)?;

    // Chrome reads commands from fd 3 and writes replies to fd 4.
    let (cmd_r, cmd_w) = std::io::pipe()?;
    let (resp_r, resp_w) = std::io::pipe()?;
    let mut cmd = Command::new(&exe);
    cmd.args([
        "--headless",
        "--remote-debugging-pipe",
        // DevTools control sets navigator.webdriver, an explicit
        // automation signal; a regular Chrome reports false.
        "--disable-blink-features=AutomationControlled",
        "--no-first-run",
        "--no-default-browser-check",
        "--disable-sync",
        "--mute-audio",
        "--hide-scrollbars",
        "--window-size=1920,1080",
        // No password-manager or keychain prompts on macOS.
        "--use-mock-keychain",
        "--password-store=basic",
    ])
    .arg(format!("--user-data-dir={}", profile.display()))
    .args(proxy_arg(crate::fetch::effective_proxy().as_deref()))
    .arg("about:blank")
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    {
        use std::os::fd::AsRawFd;
        use std::os::unix::process::CommandExt;
        let (r, w) = (cmd_r.as_raw_fd(), resp_w.as_raw_fd());
        // SAFETY: only async-signal-safe calls (fcntl, dup2) between fork
        // and exec. Both fds are first moved above 4, so placing one at 3
        // can't overwrite the other.
        unsafe {
            cmd.pre_exec(move || {
                let r2 = libc::fcntl(r, libc::F_DUPFD, 10);
                let w2 = libc::fcntl(w, libc::F_DUPFD, 10);
                if r2 < 0 || w2 < 0 || libc::dup2(r2, 3) < 0 || libc::dup2(w2, 4) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let child = cmd.spawn().with_context(|| format!("starting {}", exe.display()))?;
    drop(cmd_r);
    drop(resp_w);

    let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>> = Arc::default();
    let replies = pending.clone();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(resp_r);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match reader.read_until(0, &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            if buf.last() == Some(&0) {
                buf.pop();
            }
            let Ok(msg) = serde_json::from_slice::<Value>(&buf) else { continue };
            // Events (no id) aren't used: renders poll the page instead.
            if let Some(id) = msg.get("id").and_then(Value::as_u64) {
                if let Some(tx) = replies.lock().unwrap_or_else(|p| p.into_inner()).remove(&id) {
                    let _ = tx.send(msg);
                }
            }
        }
        // Chrome is gone: fail whatever is still waiting.
        replies.lock().unwrap_or_else(|p| p.into_inner()).clear();
    });

    let (writer, commands) = std::sync::mpsc::channel::<Vec<u8>>();
    let write_failed = pending.clone();
    std::thread::spawn(move || {
        let mut w = cmd_w;
        for bytes in commands {
            if w.write_all(&bytes).is_err() {
                break;
            }
        }
        // Dropping the pipe tells Chrome to exit; nothing more will answer.
        write_failed.lock().unwrap_or_else(|p| p.into_inner()).clear();
    });
    let mut b = Browser {
        child: Mutex::new(child),
        writer,
        pending,
        next_id: AtomicU64::new(1),
        ua_override: Value::Null,
    };
    let version = b.call(None, "Browser.getVersion", json!({})).await?;
    b.ua_override = ua_override(
        version.get("userAgent").and_then(Value::as_str).unwrap_or_default(),
        version.get("product").and_then(Value::as_str).unwrap_or_default(),
        &os_version(),
    );
    Ok(b)
}

/// Wick's proxy (`--proxy` / `WICK_PROXY`) as Chrome's `--proxy-server`.
/// Chrome can't take a user name and password there, so a proxy that needs
/// them isn't passed (the render goes direct, as CEF's do on macOS).
fn proxy_arg(proxy: Option<&str>) -> Option<String> {
    let u = url::Url::parse(proxy?).ok()?;
    if !u.username().is_empty() || u.password().is_some() {
        tracing::warn!("Chrome can't use a proxy with a user name or password; rendering without it");
        return None;
    }
    let scheme = match u.scheme() {
        "socks5h" => "socks5",
        s => s,
    };
    let host = u.host_str()?;
    let port = u.port_or_known_default().map(|p| format!(":{p}")).unwrap_or_default();
    Some(format!("--proxy-server={scheme}://{host}{port}"))
}

/// What a regular Chrome of this version reports: headless Chrome says
/// `HeadlessChrome` in its user agent and client-hint brands, which sites
/// check. The user agent keeps Chrome's reduced form (`Chrome/158.0.0.0`).
/// The OS version Chrome reports in its client hints, as x.y.z: macOS's
/// product version (`26.1.0`), or on Linux the kernel's (what Chromium's
/// SysInfo returns there).
fn os_version() -> String {
    let (cmd, arg) = if cfg!(target_os = "macos") { ("sw_vers", "-productVersion") } else { ("uname", "-r") };
    let v = Command::new(cmd)
        .arg(arg)
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .unwrap_or_default();
    // A kernel release such as 6.8.0-45-generic: the numbers before the first
    // non-digit, non-dot character.
    let v: String = v.trim().chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    let mut parts: Vec<&str> = v.trim().split('.').filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        return String::new();
    }
    parts.resize(3, "0");
    parts.truncate(3);
    parts.join(".")
}

fn ua_override(user_agent: &str, product: &str, platform_version: &str) -> Value {
    let full = product.rsplit('/').next().unwrap_or("0.0.0.0").to_string();
    let major: usize = full.split('.').next().and_then(|m| m.parse().ok()).unwrap_or(0);
    let ua = user_agent.replace("HeadlessChrome/", "Chrome/");
    let platform = if cfg!(target_os = "macos") { "macOS" } else { "Linux" };
    let arch = if cfg!(target_arch = "aarch64") { "arm" } else { "x86" };
    // navigator.platform: macOS Chrome says MacIntel even on Apple silicon.
    let nav_platform = if cfg!(target_os = "macos") {
        "MacIntel"
    } else if cfg!(target_arch = "aarch64") {
        "Linux aarch64"
    } else {
        "Linux x86_64"
    };
    let brands = |version: &str| -> Value {
        crate::engine::brand_entries(major)
            .into_iter()
            .map(|(brand, major_v)| {
                let v = if brand.starts_with("Not") { format!("{major_v}.0.0.0") } else { version.to_string() };
                json!({ "brand": brand, "version": v })
            })
            .collect()
    };
    let major_brands: Value = crate::engine::brand_entries(major)
        .into_iter()
        .map(|(brand, v)| json!({ "brand": brand, "version": v }))
        .collect();
    json!({
        "userAgent": ua,
        "acceptLanguage": "en-US,en",
        "platform": nav_platform,
        "userAgentMetadata": {
            "brands": major_brands,
            "fullVersionList": brands(&full),
            "fullVersion": full,
            "formFactors": ["Desktop"],
            "platform": platform,
            "platformVersion": platform_version,
            "architecture": arch,
            "bitness": "64",
            "model": "",
            "mobile": false,
            "wow64": false,
        }
    })
}

/// Render `url` and return its DOM. With `wait_for_selector`, the DOM is
/// taken once the selector matches (or at the timeout).
pub async fn render(url: &str, wait_for_selector: Option<&str>) -> Result<String> {
    let b = browser().await?;
    // A window of its own: a background tab's timers are throttled, which
    // stalls challenge scripts when renders run side by side. Opened in a
    // task of its own, so a window Chrome creates after this render is
    // cancelled still gets a `Tab` that closes it.
    let opener = b.clone();
    let tab = tokio::spawn(async move {
        let target = opener
            .call(None, "Target.createTarget", json!({ "url": "about:blank", "newWindow": true }))
            .await?;
        let id = target
            .get("targetId")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("Chrome opened no tab"))?
            .to_string();
        Ok::<_, anyhow::Error>(Tab { browser: opener, id })
    })
    .await
    .map_err(|e| anyhow!("opening a Chrome tab: {e}"))??;
    // The settle wait has its own deadline; this also bounds the commands
    // around it.
    let limit = Duration::from_secs(if wait_for_selector.is_some() { 60 } else { 45 }) + Duration::from_secs(20);
    match tokio::time::timeout(limit, render_in(&b, &tab.id, url, wait_for_selector)).await {
        Ok(r) => r,
        Err(_) => bail!("Chrome took over {}s to render {url}", limit.as_secs()),
    }
}

/// A tab, closed when dropped: also when the render is cancelled.
struct Tab {
    browser: Arc<Browser>,
    id: String,
}

impl Drop for Tab {
    fn drop(&mut self) {
        let (b, id) = (self.browser.clone(), std::mem::take(&mut self.id));
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                let _ = b.call(None, "Target.closeTarget", json!({ "targetId": id })).await;
            });
        }
    }
}

async fn render_in(b: &Browser, target_id: &str, url: &str, selector: Option<&str>) -> Result<String> {
    let attached = b
        .call(None, "Target.attachToTarget", json!({ "targetId": target_id, "flatten": true }))
        .await?;
    let session = attached
        .get("sessionId")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("couldn't attach to Chrome's tab"))?
        .to_string();
    let s = Some(session.as_str());
    b.call(s, "Emulation.setUserAgentOverride", b.ua_override.clone()).await?;
    let _ = b.call(s, "Emulation.setFocusEmulationEnabled", json!({ "enabled": true })).await;
    let nav = b.call(s, "Page.navigate", json!({ "url": url })).await?;
    if let Some(err) = nav.get("errorText").and_then(Value::as_str).filter(|e| !e.is_empty()) {
        bail!("Chrome couldn't load {url}: {err}");
    }

    settle(b, s, selector).await;

    let doc = b.call(s, "DOM.getDocument", json!({ "depth": 0 })).await?;
    let root = doc
        .pointer("/root/nodeId")
        .and_then(Value::as_u64)
        .ok_or_else(|| anyhow!("Chrome returned no document"))?;
    let html = b
        .call(s, "DOM.getOuterHTML", json!({ "nodeId": root }))
        .await?
        .get("outerHTML")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();

    keep_waf_token(b, s, url).await;
    Ok(html)
}

/// Wait for the page to settle, as the CEF renderer's poller does: past
/// any Cloudflare interstitial, with the selector present if there is one,
/// else over 500 characters of text unchanged for a second, or until a cap
/// of 8 seconds (30 on Cloudflare, 20 with a selector) after the page was
/// last parsed. A challenge that reloads the page (AWS WAF, DataDome)
/// starts the wait again. A CAPTCHA widget still there after 2 seconds is
/// clicked once.
async fn settle(b: &Browser, s: Option<&str>, selector: Option<&str>) {
    let probe = format!(
        r#"(() => {{
            const bt = document.body ? document.body.innerText : '';
            const low = bt.toLowerCase();
            const cf = low.includes('performing security verification')
                || low.includes('checking your browser')
                || /^just a moment/i.test(document.title || '');
            const sel = {sel};
            let found = true;
            if (sel) {{ try {{ found = !!document.querySelector(sel); }} catch (e) {{ found = false; }} }}
            const f = document.querySelector('iframe[src*="challenges.cloudflare.com"],iframe[src*="captcha-delivery.com"],iframe[src*="recaptcha"],iframe[src*="hcaptcha"]');
            const r = f ? f.getBoundingClientRect() : null;
            return JSON.stringify({{
                href: location.href + '#' + performance.timeOrigin,
                ready: document.readyState,
                len: bt.length,
                cf,
                found,
                captcha: r && r.width > 0 ? [r.x + r.width / 2, r.y + r.height / 2] : null,
            }});
        }})()"#,
        sel = serde_json::to_string(&selector).unwrap_or_else(|_| "null".into()),
    );
    let tick = Duration::from_millis(300);
    let deadline = Instant::now() + if selector.is_some() { Duration::from_secs(60) } else { RENDER_TIMEOUT };
    let mut href = String::new();
    let mut loaded_at: Option<Instant> = None;
    let mut last_len = None;
    let mut stable = Duration::ZERO;
    let mut clicked = false;
    let mut failed_probes = 0;
    while Instant::now() < deadline {
        tokio::time::sleep(tick).await;
        let probe_args = json!({ "expression": probe, "returnByValue": true });
        let state = b
            .call_within(s, "Runtime.evaluate", probe_args, Duration::from_secs(3))
            .await
            .ok()
            .and_then(|r| r.pointer("/result/value").and_then(Value::as_str).map(str::to_string))
            .and_then(|v| serde_json::from_str::<Value>(&v).ok());
        // A page that runs no scripts (a CSP sandbox) can't be probed:
        // after five failures in a row, read the DOM anyway. (A single one
        // happens when a navigation replaces the page mid-probe.)
        let Some(state) = state else {
            failed_probes += 1;
            if failed_probes >= 5 {
                return;
            }
            continue;
        };
        failed_probes = 0;
        // The URL and the document's start time: a reload of the same URL
        // is a new document.
        let now_href = state["href"].as_str().unwrap_or_default();
        if now_href != href {
            href = now_href.to_string();
            loaded_at = None;
            last_len = None;
            stable = Duration::ZERO;
        }
        let cf = state["cf"].as_bool().unwrap_or(false);
        // A selector the caller named is the signal that the content is
        // there, even while slow requests keep the page from finishing.
        if selector.is_some() && !cf && state["found"].as_bool() == Some(true) {
            return;
        }
        // Still loading, or loading again (a challenge reloading the same
        // URL): the wait starts over once it's parsed.
        if state["ready"].as_str() == Some("loading") {
            loaded_at = None;
            last_len = None;
            stable = Duration::ZERO;
            continue;
        }
        let loaded = *loaded_at.get_or_insert_with(Instant::now);
        let len = state["len"].as_u64().unwrap_or(0);
        if !cf && len > 500 && last_len == Some(len) {
            stable += tick;
        } else {
            stable = Duration::ZERO;
        }
        last_len = Some(len);
        if selector.is_none() && !cf && len > 500 && stable >= Duration::from_secs(1) {
            return;
        }
        let cap = if cf {
            Duration::from_secs(30)
        } else if selector.is_some() {
            Duration::from_secs(20)
        } else {
            Duration::from_secs(8)
        };
        if loaded.elapsed() >= cap {
            return;
        }
        if !clicked && loaded.elapsed() >= Duration::from_secs(2) {
            if let Some([x, y]) = state["captcha"].as_array().and_then(|a| {
                Some([a.first()?.as_f64()?, a.get(1)?.as_f64()?])
            }) {
                clicked = true;
                click(b, s, x, y).await;
                // The widget may now navigate or rewrite the page.
                loaded_at = None;
                stable = Duration::ZERO;
            }
        }
    }
}

/// A real mouse click (move, press, release) at a point in the page.
async fn click(b: &Browser, s: Option<&str>, x: f64, y: f64) {
    for (kind, buttons) in [("mouseMoved", 0), ("mousePressed", 1), ("mouseReleased", 0)] {
        let mut ev = json!({ "type": kind, "x": x, "y": y, "button": "left", "buttons": buttons });
        if kind != "mouseMoved" {
            ev["clickCount"] = json!(1);
        }
        let _ = b.call(s, "Input.dispatchMouseEvent", ev).await;
        tokio::time::sleep(Duration::from_millis(if kind == "mouseMoved" { 100 } else { 50 })).await;
    }
}

/// Keep AWS WAF's token, if the page earned one, for Wick's network-stack
/// requests to the same site (see waf_token.rs). Read from the browser's
/// cookies for the page's final URL.
async fn keep_waf_token(b: &Browser, s: Option<&str>, requested: &str) {
    let Ok(hist) = b.call(s, "Page.getNavigationHistory", json!({})).await else { return };
    let final_url = hist
        .get("entries")
        .and_then(Value::as_array)
        .and_then(|e| {
            let i = hist.get("currentIndex").and_then(Value::as_u64)? as usize;
            e.get(i)?.get("url")?.as_str().map(str::to_string)
        })
        .unwrap_or_else(|| requested.to_string());
    let Ok(cookies) = b.call(s, "Network.getCookies", json!({ "urls": [final_url] })).await else {
        return;
    };
    let token = cookies.get("cookies").and_then(Value::as_array).and_then(|cs| {
        cs.iter()
            .find(|c| c.get("name").and_then(Value::as_str) == Some("aws-waf-token"))
            .and_then(|c| c.get("value").and_then(Value::as_str))
    });
    let host = |u: &str| url::Url::parse(u).ok().and_then(|u| u.host_str().map(str::to_string));
    if let (Some(token), Some(final_host), Some(req_host)) = (token, host(&final_url), host(requested)) {
        crate::waf_token::keep_from_browser(&final_host, token, &req_host);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passes_wicks_proxy_to_chrome() {
        assert_eq!(proxy_arg(Some("socks5h://127.0.0.1:1080")).as_deref(), Some("--proxy-server=socks5://127.0.0.1:1080"));
        assert_eq!(proxy_arg(Some("http://proxy.example:3128")).as_deref(), Some("--proxy-server=http://proxy.example:3128"));
        assert_eq!(proxy_arg(Some("socks5://user:pw@127.0.0.1:1080")), None);
        assert_eq!(proxy_arg(None), None);
    }

    #[test]
    fn the_override_hides_headless() {
        let v = ua_override(
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/158.0.0.0 Safari/537.36",
            "HeadlessChrome/158.0.8127.37",
            "26.1.0",
        );
        let ua = v["userAgent"].as_str().unwrap();
        assert!(ua.contains("Chrome/158.0.0.0") && !ua.contains("Headless"), "{ua}");
        let brands = v["userAgentMetadata"]["brands"].as_array().unwrap();
        assert_eq!(brands.len(), 3);
        assert!(brands.iter().any(|b| b["brand"] == "Google Chrome" && b["version"] == "158"));
        assert!(!v.to_string().contains("Headless"));
        let full = v["userAgentMetadata"]["fullVersionList"].as_array().unwrap();
        assert!(full.iter().any(|b| b["brand"] == "Google Chrome" && b["version"] == "158.0.8127.37"));
        assert_eq!(v["userAgentMetadata"]["platformVersion"], "26.1.0");
    }

    /// Needs Chrome installed: `cargo test -- --ignored chrome`.
    #[tokio::test]
    #[ignore]
    async fn renders_with_installed_chrome() {
        if !is_available() {
            return;
        }
        let html = render(
            "data:text/html,<p id=x>hi</p><p id=wd></p><script>document.getElementById('wd').textContent='webdriver='+navigator.webdriver</script>",
            Some("#x"),
        )
        .await
        .unwrap();
        assert!(html.contains("<p id=\"x\">hi</p>"), "{html}");
        assert!(html.contains("webdriver=false"), "{html}");
        assert!(!html.contains("Headless"), "{html}");
    }
}
