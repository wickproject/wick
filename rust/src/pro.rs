//! CEF renderer installer (formerly "Pro activate").
//! Wick is now fully unified — CEF + stealth + auto-CAPTCHA are all free.
//! This module just installs the CEF runtime on demand since it's about a 130 MB download.

use anyhow::Result;

/// Set by `wick install cef` / `wick pro activate`: their stdout is the
/// install report. Anywhere else (an auto-install during `wick fetch`,
/// whose stdout is the page, or `wick serve --mcp`, where it's JSON-RPC)
/// install output goes to stderr.
pub static CLI_INSTALL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

macro_rules! say {
    ($($arg:tt)*) => {
        if $crate::pro::CLI_INSTALL.load(std::sync::atomic::Ordering::Relaxed)
            && !crate::analytics::is_mcp()
        {
            println!($($arg)*)
        } else {
            eprintln!($($arg)*)
        }
    };
}

/// True where `wick install cef` has a renderer to install: macOS arm64 and
/// Linux x64. Elsewhere (Linux arm64, Intel macOS) Wick runs Cronet-only
/// unless a renderer was built by hand.
pub fn cef_installable() -> bool {
    matches!(
        (std::env::consts::OS, std::env::consts::ARCH),
        ("macos", "aarch64") | ("linux", "x86_64")
    )
}

/// Install the CEF renderer (JS rendering + stealth patches).
/// Previously called "pro activate" — kept under the pro subcommand
/// for backward compatibility, but Wick is fully open source now.
pub async fn activate(_legacy_key: Option<String>) -> Result<()> {
    // Linux: blocking work (download, tar, ldd) off the async runtime, under
    // a lock so concurrent installs (in this process or another) don't race.
    #[cfg(target_os = "linux")]
    {
        let ref_name = format!("v{}", env!("CARGO_PKG_VERSION"));
        return tokio::task::spawn_blocking(move || linux::install(&ref_name))
            .await
            .map_err(|e| anyhow::anyhow!("CEF install task failed: {e}"))?;
    }

    #[allow(unreachable_code)]
    if crate::cef::cef_available() {
        if !crate::cef::renderer_outdated() {
            say!("CEF renderer already installed.");
            return Ok(());
        }
        // The installer script rebuilds a renderer that lacks the current
        // protocol marker.
        say!("Updating the CEF renderer...");
    }

    // Pin the install script + fetched source files to the same wick binary
    // version — avoids version skew between the binary, the installer, and
    // the CEF renderer sources built from main.
    let version = env!("CARGO_PKG_VERSION");
    let ref_name = format!("v{}", version);

    #[cfg(target_os = "macos")]
    {
        say!("Installing CEF renderer (about a 130 MB download)...");
        let script_url = format!(
            "https://raw.githubusercontent.com/wickproject/wick/{}/scripts/install-cef-mac.sh",
            ref_name
        );
        let to_stdout = CLI_INSTALL.load(std::sync::atomic::Ordering::Relaxed) && !crate::analytics::is_mcp();
        let mcp = crate::analytics::is_mcp();
        let cmd_line = format!("curl -fsSL {} | WICK_VERSION={} bash", script_url, version);
        let run = cmd_line.clone();
        // A long blocking download: keep it off the async workers.
        let status = tokio::task::spawn_blocking(move || {
            std::process::Command::new("bash")
                // So a failed curl (offline, missing tag) fails the pipeline;
                // bash reading an empty script would exit 0.
                .args(["-o", "pipefail", "-c", &run])
                // In MCP mode stdin/stdout carry JSON-RPC: keep the installer
                // off both. The CLI keeps its normal terminal output.
                .stdin(if mcp { std::process::Stdio::null() } else { std::process::Stdio::inherit() })
                // Same rule as say!: stdout only for `wick install cef` itself.
                .stdout(if to_stdout { std::process::Stdio::inherit() } else { std::process::Stdio::from(std::io::stderr()) })
                .status()
        })
        .await
        .map_err(|e| anyhow::anyhow!("CEF installer task failed: {e}"))??;
        if !status.success() {
            say!("Auto-install failed. Run manually:");
            say!("  {}", cmd_line);
            anyhow::bail!("the CEF installer script failed ({status})");
        }
    }

    let _ = &ref_name;
    Ok(())
}

/// Linux: the release ships a prebuilt bundle (rust/cef/package-linux.sh:
/// CEF runtime + wick-renderer + wick-helper, built on glibc 2.31), which
/// unpacks into <wick-home>/cef without root. CEF's own system libraries
/// (nss, X11 client libs, alsa...) come from the distro: when any are
/// missing the install fails with the command that installs them.
#[cfg(target_os = "linux")]
mod linux {
    use anyhow::{bail, Context, Result};
    use std::io::Write;
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::sync::Mutex;

    static IN_PROCESS: Mutex<()> = Mutex::new(());

    pub fn install(ref_name: &str) -> Result<()> {
        let _guard = IN_PROCESS.lock().unwrap_or_else(|e| e.into_inner());
        // Never install executables under the shared /tmp fallback that
        // wick_home() uses without a usable HOME (see cef::real_home).
        let Some(real_home) = crate::cef::real_home() else {
            bail!("HOME is not set to an absolute path; set it so the CEF renderer installs into ~/.wick/cef");
        };
        let home = real_home.join(".wick");
        std::fs::create_dir_all(&home)?;
        // Held for the whole install; another wick process waits here (at
        // most as long as the download's timeout).
        let lock = std::fs::File::create(home.join("cef.lock"))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                say!("Waiting for another wick process to finish installing the CEF renderer...");
                lock.lock().context("locking the CEF install")?;
            }
            Err(e) => return Err(anyhow::anyhow!("locking the CEF install: {e}")),
        }
        // An install interrupted mid-swap leaves the previous renderer only
        // in .cef-old: put it back before cleaning up.
        let ours = home.join("cef");
        let old = home.join(".cef-old");
        // A symlink there whose target no longer exists counts as missing
        // (not one whose target is just unreachable now: unmounted,
        // permissions).
        if std::fs::symlink_metadata(&ours).is_ok_and(|m| m.file_type().is_symlink())
            && matches!(std::fs::metadata(&ours), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
        {
            std::fs::remove_file(&ours)
                .with_context(|| format!("removing the dangling symlink {}", ours.display()))?;
        }
        if std::fs::symlink_metadata(&ours).is_err() && old.join("wick-renderer").is_file() {
            std::fs::rename(&old, &ours).with_context(|| {
                format!(
                    "restoring the previous CEF renderer from {} (move it to {} by hand)",
                    old.display(),
                    ours.display()
                )
            })?;
        }
        // Leftovers from installs that were interrupted (Ctrl-C, SIGKILL).
        for entry in std::fs::read_dir(&home)?.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(".cef-download") || name.starts_with(".cef-old") {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
        // Already installed: kept unless it's a bundle this installer put
        // in ~/.wick/cef for a different wick version (then an upgrade
        // brings a matching one). A renderer installed elsewhere (/opt/wick)
        // or built by hand (no WICK_VERSION) is left alone.
        let version_file = ours.join("WICK_VERSION");
        if crate::cef::renderer_present() {
            let ours_in_use = crate::cef::renderer_dir().is_some_and(|d| d == ours);
            let installed = std::fs::read_to_string(&version_file).ok();
            let outdated = ours_in_use && installed.as_deref().is_some_and(|v| v.trim() != ref_name);
            if !outdated {
                say!("CEF renderer already installed.");
                return check_libs();
            }
            say!("Updating the CEF renderer to {ref_name}...");
        }
        let arch = match std::env::consts::ARCH {
            "x86_64" => "amd64",
            other => bail!(
                "no prebuilt CEF renderer for Linux {other}; build one with rust/cef/build-linux.sh"
            ),
        };
        let name = format!("wick-renderer-linux-{arch}.tar.gz");
        // WICK_CEF_DOWNLOAD_BASE overrides the release URL (tests).
        let base = std::env::var("WICK_CEF_DOWNLOAD_BASE").unwrap_or_else(|_| {
            format!("https://github.com/wickproject/wick/releases/download/{ref_name}")
        });
        let tmp = home.join(".cef-download");
        std::fs::create_dir_all(&tmp)?;
        let updating = crate::cef::renderer_present();
        let result = fetch_and_unpack(&base, &name, &tmp, &home, ref_name);
        let _ = std::fs::remove_dir_all(&tmp);
        result?;
        say!("CEF renderer installed in {}.", ours.display());
        if updating {
            say!("Restart any running wick servers to use it.");
        }
        check_libs()
    }

    fn client() -> Result<reqwest::blocking::Client> {
        Ok(reqwest::blocking::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(30))
            // Bounds a stalled download, which holds the install lock: 30
            // minutes covers 130 MB at about 75 KB/s.
            .timeout(std::time::Duration::from_secs(30 * 60))
            .user_agent(concat!("wick/", env!("CARGO_PKG_VERSION")))
            .build()?)
    }

    /// Without trusted root certificates (minimal container images), HTTPS
    /// fails with an opaque TLS error; say what to install instead. Asks the
    /// same loader the TLS client uses, so it agrees with it about
    /// SSL_CERT_FILE/SSL_CERT_DIR and every distro's bundle locations.
    fn require_ca_store(base: &str) -> Result<()> {
        if !base.starts_with("https://") {
            return Ok(());
        }
        let loaded = rustls_native_certs::load_native_certs();
        if !loaded.certs.is_empty() {
            return Ok(());
        }
        let why: Vec<String> = loaded.errors.iter().map(|e| e.to_string()).collect();
        let custom = ["SSL_CERT_FILE", "SSL_CERT_DIR"].iter().any(|v| std::env::var_os(v).is_some());
        let cmd = if has("apt-get") {
            "sudo apt-get update && sudo apt-get install -y ca-certificates"
        } else if has("dnf") {
            "sudo dnf install -y ca-certificates"
        } else {
            "install your distribution's ca-certificates package"
        };
        let detail = if why.is_empty() { String::new() } else { format!(" ({})", why.join("; ")) };
        if custom {
            // The loader reads only these when set; installing the system
            // bundle wouldn't help.
            bail!(
                "no CA certificates could be loaded from SSL_CERT_FILE / SSL_CERT_DIR{detail}, so the CEF renderer can't be downloaded over HTTPS. Point them at a valid bundle, or unset them to use the system's."
            );
        }
        bail!(
            "no CA certificates could be loaded on this system{detail}, so the CEF renderer can't be downloaded over HTTPS. Install them with:\n  {cmd}"
        )
    }

    fn fetch_and_unpack(base: &str, name: &str, tmp: &Path, home: &Path, ref_name: &str) -> Result<()> {
        require_ca_store(base)?;
        let client = client()?;
        let want = client
            .get(format!("{base}/{name}.sha256"))
            .send()
            .and_then(|r| r.error_for_status())
            .and_then(|r| r.text())
            .with_context(|| format!("downloading {base}/{name}.sha256"))?;
        let want = want.split_whitespace().next().unwrap_or("").to_string();
        if want.len() != 64 {
            bail!("{name}.sha256 is not a SHA-256 checksum");
        }
        say!("Downloading the CEF renderer (~130 MB)...");
        let tarball = tmp.join(name);
        let mut resp = client
            .get(format!("{base}/{name}"))
            .send()
            .and_then(|r| r.error_for_status())
            .with_context(|| format!("downloading {base}/{name}"))?;
        let mut file = std::fs::File::create(&tarball)?;
        std::io::copy(&mut resp, &mut file).with_context(|| format!("downloading {base}/{name}"))?;
        file.flush()?;
        let got = Command::new("sha256sum").arg(&tarball).stdin(Stdio::null()).output()
            .context("running sha256sum")?;
        let got = String::from_utf8_lossy(&got.stdout).split_whitespace().next().unwrap_or("").to_string();
        if got != want {
            bail!("checksum mismatch for {name} (expected {want}, got {got:?})");
        }
        let ok = Command::new("tar").arg("xzf").arg(&tarball).arg("-C").arg(tmp)
            .stdin(Stdio::null()).stdout(Stdio::null())
            .status()
            .context("running tar")?
            .success();
        if !ok || !tmp.join("cef").join("wick-renderer").is_file() {
            bail!("{name} did not unpack to a cef/ directory with wick-renderer");
        }
        // Marks this as the installer's bundle for this version (so an
        // upgrade replaces it). Written before the swap, so an installed
        // bundle always has it.
        std::fs::write(tmp.join("cef").join("WICK_VERSION"), format!("{ref_name}\n"))
            .context("writing WICK_VERSION")?;
        // Swap the new directory in, replacing a broken or older install.
        let dest = home.join("cef");
        let old = home.join(".cef-old");
        let _ = std::fs::remove_dir_all(&old);
        if dest.exists() {
            std::fs::rename(&dest, &old)?;
        }
        if let Err(e) = std::fs::rename(tmp.join("cef"), &dest) {
            if old.exists() {
                let _ = std::fs::rename(&old, &dest);
            }
            return Err(e).context("moving the CEF renderer into place");
        }
        let _ = std::fs::remove_dir_all(&old);
        Ok(())
    }

    /// Package names for each library libcef.so needs: Debian/Ubuntu names
    /// before and after the 64-bit time_t rename (Ubuntu 24.04, Debian 13),
    /// then the Fedora/RHEL name.
    const PACKAGES: &[(&str, &str, &str, &str)] = &[
        ("libglib-2.0.so.0", "libglib2.0-0", "libglib2.0-0t64", "glib2"),
        ("libgobject-2.0.so.0", "libglib2.0-0", "libglib2.0-0t64", "glib2"),
        ("libgio-2.0.so.0", "libglib2.0-0", "libglib2.0-0t64", "glib2"),
        ("libnspr4.so", "libnspr4", "libnspr4", "nspr"),
        ("libnss3.so", "libnss3", "libnss3", "nss"),
        ("libnssutil3.so", "libnss3", "libnss3", "nss-util"),
        ("libsmime3.so", "libnss3", "libnss3", "nss"),
        ("libdbus-1.so.3", "libdbus-1-3", "libdbus-1-3", "dbus-libs"),
        ("libatk-1.0.so.0", "libatk1.0-0", "libatk1.0-0t64", "atk"),
        ("libatk-bridge-2.0.so.0", "libatk-bridge2.0-0", "libatk-bridge2.0-0t64", "at-spi2-atk"),
        ("libatspi.so.0", "libatspi2.0-0", "libatspi2.0-0t64", "at-spi2-core"),
        ("libcups.so.2", "libcups2", "libcups2t64", "cups-libs"),
        ("libdrm.so.2", "libdrm2", "libdrm2", "libdrm"),
        ("libX11.so.6", "libx11-6", "libx11-6", "libX11"),
        ("libXcomposite.so.1", "libxcomposite1", "libxcomposite1", "libXcomposite"),
        ("libXdamage.so.1", "libxdamage1", "libxdamage1", "libXdamage"),
        ("libXext.so.6", "libxext6", "libxext6", "libXext"),
        ("libXfixes.so.3", "libxfixes3", "libxfixes3", "libXfixes"),
        ("libXrandr.so.2", "libxrandr2", "libxrandr2", "libXrandr"),
        ("libxcb.so.1", "libxcb1", "libxcb1", "libxcb"),
        ("libxkbcommon.so.0", "libxkbcommon0", "libxkbcommon0", "libxkbcommon"),
        ("libgbm.so.1", "libgbm1", "libgbm1", "mesa-libgbm"),
        ("libexpat.so.1", "libexpat1", "libexpat1", "expat"),
        ("libcairo.so.2", "libcairo2", "libcairo2", "cairo"),
        ("libpango-1.0.so.0", "libpango-1.0-0", "libpango-1.0-0", "pango"),
        ("libudev.so.1", "libudev1", "libudev1", "systemd-libs"),
        ("libasound.so.2", "libasound2", "libasound2t64", "alsa-lib"),
    ];

    fn has(cmd: &str) -> bool {
        Command::new("sh").args(["-c", &format!("command -v {cmd}")]).stdin(Stdio::null())
            .stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
    }

    /// Ubuntu 24.04+ and Debian 13+ use the t64 package names.
    fn t64_era() -> bool {
        let Ok(os) = std::fs::read_to_string("/etc/os-release") else { return false };
        let field = |k: &str| {
            os.lines()
                .find_map(|l| l.strip_prefix(&format!("{k}=")))
                .map(|v| v.trim_matches('"').to_string())
                .unwrap_or_default()
        };
        let major = field("VERSION_ID").split('.').next().and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
        match field("ID").as_str() {
            "ubuntu" => major >= 24,
            "debian" => major >= 13,
            _ => false,
        }
    }

    /// The apt name: whichever apt knows as a real package, falling back to
    /// the release's naming when the package lists are empty.
    fn apt_pick(old: &str, new: &str) -> String {
        if old == new {
            return old.to_string();
        }
        for c in [new, old] {
            let out = Command::new("apt-cache").args(["show", "--no-all-versions", c])
                .stdin(Stdio::null()).stderr(Stdio::null()).output();
            if out.is_ok_and(|o| o.status.success() && !o.stdout.is_empty()) {
                return c.to_string();
            }
        }
        if t64_era() { new } else { old }.to_string()
    }

    /// Fails, after saying what to install, when libcef.so's system
    /// libraries aren't all present.
    pub fn check_libs() -> Result<()> {
        let Some(found) = crate::cef::missing_libs() else {
            say!("Couldn't check CEF's system libraries (is ldd installed?).");
            return Ok(());
        };
        if found.is_empty() {
            return Ok(());
        }
        if !found.versions.is_empty() {
            say!(
                "This CEF renderer needs newer system libraries than this system has ({}). \
                 Upgrade the OS, or build the renderer here with rust/cef/build-linux.sh.",
                found.versions.join(", ")
            );
            if found.libs.is_empty() {
                bail!("the CEF renderer can't start on this system's library versions");
            }
        }
        let missing = found.libs;
        say!("CEF needs these system libraries, which are missing: {}", missing.join(" "));
        let apt = has("apt-get");
        let dnf = !apt && has("dnf");
        let mut pkgs: Vec<String> = Vec::new();
        let mut unknown: Vec<String> = Vec::new();
        for lib in &missing {
            match PACKAGES.iter().find(|(l, ..)| l == lib) {
                Some((_, old, new, _)) if apt => pkgs.push(apt_pick(old, new)),
                Some((_, _, _, rpm)) if dnf => pkgs.push(rpm.to_string()),
                _ => unknown.push(lib.clone()),
            }
        }
        pkgs.sort();
        pkgs.dedup();
        if !pkgs.is_empty() {
            if apt {
                say!("Install them with:\n  sudo apt-get update && sudo apt-get install -y {}", pkgs.join(" "));
            } else {
                say!("Install them with:\n  sudo dnf install -y {}", pkgs.join(" "));
            }
        }
        if !unknown.is_empty() {
            say!("Install the packages that provide: {}", unknown.join(" "));
        }
        bail!("the CEF renderer can't start until those libraries are installed")
    }
}

/// Show CEF renderer install status.
pub async fn status() -> Result<()> {
    if crate::cef::renderer_present() {
        println!("Wick: unified open source (MIT)");
        match crate::cef::stale_renderer() {
            Some((_, true)) => {
                println!("CEF renderer: installed, update available (run: wick install cef)")
            }
            Some((path, false)) => println!(
                "CEF renderer: installed at {}, built from older sources: rebuild it from \
                 rust/cef for the current renderer",
                path.display()
            ),
            None => println!("CEF renderer: installed"),
        }
        #[cfg(target_os = "linux")]
        let _ = linux::check_libs();
    } else {
        println!("Wick: unified open source (MIT)");
        println!("CEF renderer: not installed");
        if cef_installable() {
            println!("  Run: wick install cef");
        } else {
            println!("  No prebuilt renderer for this platform; build one with rust/cef/build-linux.sh");
        }
    }
    Ok(())
}

/// Legacy key loader — kept for compatibility with code that still
/// references WICK_KEY (e.g. the tunnel/release endpoints). No-op
/// for typical users now.
pub fn load_key() -> Option<String> {
    std::env::var("WICK_KEY").ok().filter(|s| !s.is_empty())
}
