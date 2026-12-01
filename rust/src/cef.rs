use anyhow::{bail, Result};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

const RENDER_TIMEOUT: Duration = Duration::from_secs(60);
const BINDWG_PATH: &str = "/usr/local/lib/bindwg.so";

/// Persistent CEF daemon. Stays alive across requests for cookie
/// persistence (required for AWS WAF challenge → reload cycles).
static DAEMON: std::sync::LazyLock<Mutex<Option<DaemonProcess>>> =
    std::sync::LazyLock::new(|| Mutex::new(None));

/// Takes ownership of the daemon's stdin/stdout so a single persistent
/// BufReader is reused across requests — avoids losing bytes buffered
/// ahead of the current length-prefixed response.
struct DaemonProcess {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    /// Whether this daemon was *effectively* spawned with the residential
    /// tunnel (LD_PRELOAD bindwg.so actually applied — i.e. requested AND the
    /// WireGuard interface + bindwg were present). The daemon is a
    /// process-wide singleton, so a later request whose effective mode differs
    /// must respawn it — see `ensure_daemon`.
    use_residential: bool,
}

/// Render with default options (no residential tunnel, no selector wait).
pub async fn render(url: &str) -> Result<String> {
    render_with(url, RenderOptions::default()).await
}

/// Per-request knobs for the CEF renderer.
///
/// `wait_for_selector` tells the renderer to delay the DOM dump until the
/// given CSS selector exists in the document. Used to read SPA content
/// that loads via XHR after initial hydration (X timelines, etc).
#[derive(Debug, Clone, Default)]
pub struct RenderOptions {
    pub use_residential: bool,
    pub wait_for_selector: Option<String>,
}

pub async fn render_with_residential(url: &str, use_residential: bool) -> Result<String> {
    render_with(
        url,
        RenderOptions {
            use_residential,
            ..Default::default()
        },
    )
    .await
}

pub async fn render_with(url: &str, opts: RenderOptions) -> Result<String> {
    if backend(&opts) == Some(Backend::Chrome) {
        return crate::chrome::render(url, opts.wait_for_selector.as_deref()).await;
    }
    let url = url.to_string();
    tokio::task::spawn_blocking(move || render_blocking(&url, &opts))
        .await
        .map_err(|e| anyhow::anyhow!("spawn_blocking: {}", e))?
}

/// Blocking render via daemon's stdin/stdout protocol.
fn render_blocking(url: &str, opts: &RenderOptions) -> Result<String> {
    ensure_daemon(opts.use_residential)?;

    let mut daemon = DAEMON.lock().map_err(|e| anyhow::anyhow!("lock: {}", e))?;
    let proc = daemon.as_mut().ok_or_else(|| anyhow::anyhow!("daemon not started"))?;

    // Protocol: "URL\n" or "URL\tSELECTOR\n". The daemon strips
    // single-quote / backslash from the selector to keep it safe to splice
    // into a JS string literal, so callers don't have to JS-escape.
    match opts.wait_for_selector.as_deref() {
        Some(sel) if !sel.is_empty() => {
            writeln!(proc.stdin, "{}\t{}", url, sel)?;
        }
        _ => {
            writeln!(proc.stdin, "{}", url)?;
        }
    }
    proc.stdin.flush()?;

    // Read length-prefixed response using the persistent BufReader.
    // (Don't wrap a temporary BufReader here — read-ahead bytes would
    // be lost when it drops, desynchronizing subsequent renders.)
    let mut len_line = String::new();
    proc.stdout.read_line(&mut len_line)?;
    let byte_count: usize = len_line.trim().parse()
        .map_err(|e| anyhow::anyhow!("bad response '{}': {}", len_line.trim(), e))?;

    if byte_count == 0 {
        bail!("wick-renderer returned 0 bytes for {}", url);
    }

    let mut html_buf = vec![0u8; byte_count];
    proc.stdout.read_exact(&mut html_buf)?;

    let mut html = String::from_utf8_lossy(&html_buf).into_owned();
    if let Some(host) = url::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_string)) {
        crate::waf_token::take_from_render(&mut html, &host);
    }
    Ok(html)
}

/// Whether a CEF render asking for the residential tunnel would get it: a
/// WireGuard interface is up and bindwg is installed.
fn residential_tunnel_up() -> bool {
    wireguard_active() && std::path::Path::new(BINDWG_PATH).exists()
}

fn ensure_daemon(use_residential: bool) -> Result<()> {
    // EFFECTIVE residential mode: the tunnel only actually applies when a
    // WireGuard interface is up AND bindwg is present. Track and compare the
    // effective mode (not the requested one) so we neither (a) keep a
    // non-residential daemon when residential was requested but the tunnel was
    // down at spawn and later comes up, nor (b) respawn needlessly when the
    // effective mode already matches a non-residential request.
    let want_residential = use_residential && residential_tunnel_up();

    let mut daemon = DAEMON.lock().map_err(|e| anyhow::anyhow!("lock: {}", e))?;

    // Reuse the existing daemon only if it's alive AND already in the
    // effective residential mode we need. The daemon is a process-wide
    // singleton whose tunnel is fixed at spawn (LD_PRELOAD), so reusing one in
    // the wrong mode would route through the wrong exit. On a mismatch, kill
    // and respawn.
    if let Some(ref mut d) = *daemon {
        match d.child.try_wait() {
            Ok(Some(_)) => { *daemon = None; }
            Ok(None) if d.use_residential == want_residential => return Ok(()),
            Ok(None) => {
                let _ = d.child.kill();
                *daemon = None;
            }
            Err(_) => { *daemon = None; }
        }
    }

    let renderer_path = find_renderer()?;
    let renderer_dir = renderer_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("no parent dir"))?
        .to_path_buf();

    // No URL arg = daemon mode
    let mut cmd = Command::new(&renderer_path);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());

    // Xvfb for Linux WebGL, when it's installed. Only point the renderer at
    // :99 if that X server is actually up: with DISPLAY set and no server,
    // CEF fails to initialize, while with no DISPLAY it runs headless.
    #[cfg(target_os = "linux")]
    if std::env::var("DISPLAY").is_err() {
        if !xvfb_running() {
            let spawned = std::process::Command::new("Xvfb")
                .args([":99", "-screen", "0", "1920x1080x24"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .is_ok();
            if spawned {
                std::thread::sleep(Duration::from_secs(1));
            }
        }
        if xvfb_running() {
            cmd.env("DISPLAY", ":99");
        }
    }

    // LD_LIBRARY_PATH. On Linux with a display, also include the multiarch
    // system lib dir (e.g. x86_64-linux-gnu, aarch64-linux-gnu) so Xvfb-dep
    // libraries resolve correctly regardless of architecture.
    let lib_path = match std::env::var("LD_LIBRARY_PATH") {
        Ok(existing) => {
            #[cfg(target_os = "linux")]
            {
                let mut parts = Vec::new();
                if std::env::var("DISPLAY").is_ok() || xvfb_running() {
                    if let Some(multiarch) = linux_multiarch_lib_dir() {
                        parts.push(multiarch.display().to_string());
                    }
                }
                parts.push(renderer_dir.display().to_string());
                parts.push(existing);
                parts.join(":")
            }
            #[cfg(not(target_os = "linux"))]
            format!("{}:{}", renderer_dir.display(), existing)
        }
        Err(_) => renderer_dir.display().to_string(),
    };
    cmd.env("LD_LIBRARY_PATH", &lib_path);

    if want_residential {
        // Append rather than clobber any existing LD_PRELOAD.
        let preload = match std::env::var("LD_PRELOAD") {
            Ok(existing) if !existing.trim().is_empty() => {
                format!("{} {}", BINDWG_PATH, existing)
            }
            _ => BINDWG_PATH.to_string(),
        };
        cmd.env("LD_PRELOAD", preload);
    }

    let mut child = cmd.spawn().map_err(|e| {
        anyhow::anyhow!("failed to start daemon {:?}: {}", renderer_path, e)
    })?;

    let stdin = child.stdin.take()
        .ok_or_else(|| anyhow::anyhow!("daemon stdin unavailable"))?;
    let stdout = BufReader::new(
        child.stdout.take()
            .ok_or_else(|| anyhow::anyhow!("daemon stdout unavailable"))?
    );

    // Wait for CEF to initialize
    std::thread::sleep(Duration::from_secs(2));

    *daemon = Some(DaemonProcess { child, stdin, stdout, use_residential: want_residential });
    Ok(())
}

fn kill_daemon() {
    if let Ok(mut d) = DAEMON.lock() {
        if let Some(ref mut proc) = *d {
            let _ = proc.child.kill();
        }
        *d = None;
    }
}

/// True when Wick can render a page: the CEF renderer (see
/// [`cef_available`]) or the user's Google Chrome (see [`backend`]).
pub fn is_available() -> bool {
    backend(&RenderOptions::default()).is_some()
}

/// True when the CEF renderer is installed and, on Linux, the system
/// libraries libcef.so needs are present (otherwise it can't start).
pub fn cef_available() -> bool {
    find_renderer().is_ok() && libs_ok()
}

/// " + CEF" or " + Chrome" for version lines: the renderer in use, if any.
pub fn version_suffix() -> &'static str {
    match backend(&RenderOptions::default()) {
        Some(Backend::Cef) => " + CEF",
        Some(Backend::Chrome) => " + Chrome",
        None => "",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Cef,
    Chrome,
}

/// Which browser renders: `WICK_RENDERER` (`cef` or `chrome`) when that one
/// is available; otherwise the CEF renderer when it's installed, else the
/// user's own Google Chrome. The residential tunnel only works with CEF, so
/// a render that asks for it uses CEF when the tunnel is actually up.
pub fn backend(opts: &RenderOptions) -> Option<Backend> {
    let cef = cef_available();
    let chrome = || crate::chrome::is_available();
    match std::env::var("WICK_RENDERER").ok().map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("chrome") if chrome() => return Some(Backend::Chrome),
        Some("cef") if cef => return Some(Backend::Cef),
        _ => {}
    }
    if opts.use_residential && cef && residential_tunnel_up() {
        return Some(Backend::Cef);
    }
    if cef {
        Some(Backend::Cef)
    } else if chrome() {
        Some(Backend::Chrome)
    } else {
        None
    }
}

/// True when renderer files exist, whether or not they can start.
#[allow(dead_code)]
pub fn renderer_present() -> bool {
    find_renderer().is_ok()
}

/// HOME as an absolute path. An empty or relative HOME would make the
/// renderer path relative to the working directory, where anyone could
/// plant one; the /tmp fallback Wick uses for data is shared, so it isn't
/// used for executables either.
pub(crate) fn real_home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from).filter(|p| p.is_absolute())
}

/// Linux: what libcef.so needs that the system lacks, from `ldd`.
#[derive(Default, Debug, PartialEq)]
pub struct MissingLibs {
    /// Libraries not found at all (`libnss3.so => not found`).
    pub libs: Vec<String>,
    /// Version requirements an installed library doesn't meet (`version
    /// `GLIBC_2.38' not found`): the system is too old for this renderer.
    pub versions: Vec<String>,
}

#[allow(dead_code)]
impl MissingLibs {
    pub fn is_empty(&self) -> bool {
        self.libs.is_empty() && self.versions.is_empty()
    }
}

/// Checks libcef.so with `ldd`; None when it couldn't be checked.
#[cfg(target_os = "linux")]
pub fn missing_libs() -> Option<MissingLibs> {
    let dir = find_renderer().ok()?.parent()?.to_path_buf();
    let out = Command::new("ldd").arg(dir.join("libcef.so")).stdin(Stdio::null()).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    Some(parse_ldd(&text))
}

/// Parses `ldd` output: `soname => not found` lines are missing libraries;
/// `...: version `X' not found` lines are unmet version requirements (their
/// first word is a file path, not a library to install).
#[allow(dead_code)]
fn parse_ldd(text: &str) -> MissingLibs {
    let mut m = MissingLibs::default();
    for line in text.lines() {
        let line = line.trim();
        if let Some((name, rest)) = line.split_once("=>") {
            if rest.trim() == "not found" {
                m.libs.push(name.trim().to_string());
            }
        } else if let Some(i) = line.find("version `") {
            if line.contains("not found") {
                let v = &line[i + "version `".len()..];
                m.versions.push(v.split('\'').next().unwrap_or(v).to_string());
            }
        }
    }
    m.libs.sort();
    m.libs.dedup();
    m.versions.sort();
    m.versions.dedup();
    m
}

/// Cached: a pass sticks; a failure is rechecked after a minute, so a
/// long-running server notices libraries installed meanwhile.
#[cfg(target_os = "linux")]
fn libs_ok() -> bool {
    static LAST: Mutex<Option<(bool, std::time::Instant)>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((ok, at)) = *last {
        if ok || at.elapsed() < Duration::from_secs(60) {
            return ok;
        }
    }
    let ok = missing_libs().is_none_or(|m| m.is_empty());
    *last = Some((ok, std::time::Instant::now()));
    ok
}

#[cfg(not(target_os = "linux"))]
fn libs_ok() -> bool {
    true
}

/// The directory holding the renderer that would be used, if any.
#[allow(dead_code)]
pub fn renderer_dir() -> Option<PathBuf> {
    find_renderer().ok().and_then(|p| p.parent().map(|d| d.to_path_buf()))
}

/// True when an X server is accepting connections on display :99. A lock
/// file or pid left behind by a dead Xvfb doesn't count.
#[cfg(target_os = "linux")]
fn xvfb_running() -> bool {
    std::os::unix::net::UnixStream::connect("/tmp/.X11-unix/X99").is_ok()
}

/// The protocol marker the current renderer source carries (renderer.m,
/// renderer_linux.c). A renderer without it predates the current protocol
/// (v7: a regular Chrome's client hints; v6: built against CEF 158; v5 added
/// the get_source fallback for pages that run no scripts).
const RENDERER_PROTOCOL: &[u8] = b"WICK_RENDERER_PROTOCOL=v7-chrome-hints";

/// True when the renderer in use is one `wick install cef` manages (under
/// ~/.wick/cef) and is older than this wick's renderer protocol, so that
/// command updates it. A renderer next to the binary or in /opt/wick is
/// left to whoever put it there.
pub(crate) fn renderer_outdated() -> bool {
    matches!(stale_renderer(), Some((_, true)))
}

/// The renderer in use, if it predates this wick's renderer protocol, and
/// whether `wick install cef` manages (and so can update) it.
pub(crate) fn stale_renderer() -> Option<(PathBuf, bool)> {
    let path = find_renderer().ok()?;
    let bin = std::fs::read(&path).ok()?;
    if bin.windows(RENDERER_PROTOCOL.len()).any(|w| w == RENDERER_PROTOCOL) {
        return None;
    }
    let mut managed = real_home().is_some_and(|h| path.starts_with(h.join(".wick").join("cef")));
    // On Linux the installer updates only a bundle it put there, marked by
    // WICK_VERSION; it leaves a hand-built renderer in ~/.wick/cef alone.
    if cfg!(target_os = "linux") {
        managed = managed && path.parent().is_some_and(|d| d.join("WICK_VERSION").exists());
    }
    Some((path, managed))
}

fn find_renderer() -> Result<PathBuf> {
    let locations = [
        std::env::current_exe().ok().and_then(|p| {
            p.parent()
                .map(|d| d.join("wick-renderer.app/Contents/MacOS/wick-renderer"))
        }),
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("wick-renderer"))),
        Some(PathBuf::from("/opt/wick/wick-renderer")),
        // Where `wick install cef` puts it. Only under a real HOME: the
        // wick-home fallback for an unset HOME is a shared /tmp directory,
        // and executing a renderer another user could plant there would be
        // a privilege escalation.
        real_home().map(|h| h.join(".wick").join("cef").join("wick-renderer")),
        real_home().map(|h| {
            h.join(".wick")
                .join("cef")
                .join("wick-renderer.app/Contents/MacOS/wick-renderer")
        }),
    ];

    for loc in locations.iter().flatten() {
        if loc.exists() {
            return Ok(loc.clone());
        }
    }

    bail!("wick-renderer not found")
}

#[cfg(target_os = "linux")]
fn linux_multiarch_lib_dir() -> Option<PathBuf> {
    // Prefer dpkg-architecture when available (Debian/Ubuntu).
    if let Ok(output) = Command::new("dpkg-architecture")
        .arg("-qDEB_HOST_MULTIARCH")
        .output()
    {
        if output.status.success() {
            let triplet = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !triplet.is_empty() {
                let path = PathBuf::from(format!("/usr/lib/{}", triplet));
                if path.is_dir() {
                    return Some(path);
                }
            }
        }
    }

    // Fallback: scan /usr/lib for any *-linux-gnu dir.
    let entries = std::fs::read_dir("/usr/lib").ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                if name.ends_with("-linux-gnu") {
                    return Some(path);
                }
            }
        }
    }
    None
}

fn wireguard_active() -> bool {
    #[cfg(target_os = "linux")]
    { std::path::Path::new("/sys/class/net/wg-wick").exists() }
    #[cfg(not(target_os = "linux"))]
    { false }
}

#[cfg(test)]
mod ldd_tests {
    use super::parse_ldd;

    #[test]
    fn separates_missing_libraries_from_version_errors() {
        let out = "\
\tlinux-vdso.so.1 (0x00007ffd)
\tlibnss3.so => not found
\tlibglib-2.0.so.0 => /lib/x86_64-linux-gnu/libglib-2.0.so.0 (0x00007f)
\tlibasound.so.2 => not found
\tlibnss3.so => not found
/home/u/.wick/cef/libcef.so: /lib/x86_64-linux-gnu/libc.so.6: version `GLIBC_2.38' not found (required by /home/u/.wick/cef/libcef.so)
";
        let m = parse_ldd(out);
        assert_eq!(m.libs, vec!["libasound.so.2", "libnss3.so"]);
        assert_eq!(m.versions, vec!["GLIBC_2.38"]);
        assert!(parse_ldd("\tlibc.so.6 => /lib/libc.so.6 (0x1)\n").is_empty());
    }
}
