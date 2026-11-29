//! CEF renderer installer (formerly "Pro activate").
//! Wick is now fully unified — CEF + stealth + auto-CAPTCHA are all free.
//! This module just installs the CEF runtime on demand since it's ~200MB.

use anyhow::Result;

/// Prints to stdout from the CLI, but to stderr inside `wick serve --mcp`,
/// where stdout is the JSON-RPC channel (an install can run mid-session
/// via WICK_AUTO_INSTALL_CEF).
macro_rules! say {
    ($($arg:tt)*) => {
        if crate::analytics::is_mcp() { eprintln!($($arg)*) } else { println!($($arg)*) }
    };
}

/// Install the CEF renderer (JS rendering + stealth patches).
/// Previously called "pro activate" — kept under the pro subcommand
/// for backward compatibility, but Wick is fully open source now.
pub async fn activate(_legacy_key: Option<String>) -> Result<()> {
    if crate::cef::is_available() {
        say!("CEF renderer already installed.");
        return Ok(());
    }

    // Pin the install script + fetched source files to the same wick binary
    // version — avoids version skew between the binary, the installer, and
    // the CEF renderer sources built from main.
    let version = env!("CARGO_PKG_VERSION");
    let ref_name = format!("v{}", version);

    #[cfg(target_os = "macos")]
    {
        say!("Installing CEF renderer (~200 MB download)...");
        let script_url = format!(
            "https://raw.githubusercontent.com/wickproject/wick/{}/scripts/install-cef-mac.sh",
            ref_name
        );
        let status = std::process::Command::new("bash")
            .arg("-c")
            .arg(format!("curl -fsSL {} | WICK_VERSION={} bash", script_url, version))
            // In MCP mode stdin/stdout carry JSON-RPC: keep the installer
            // off both. The CLI keeps its normal terminal output.
            .stdin(if crate::analytics::is_mcp() { std::process::Stdio::null() } else { std::process::Stdio::inherit() })
            .stdout(if crate::analytics::is_mcp() { std::process::Stdio::from(std::io::stderr()) } else { std::process::Stdio::inherit() })
            .status()?;
        if !status.success() {
            say!("Auto-install failed. Run manually:");
            say!("  curl -fsSL {} | WICK_VERSION={} bash", script_url, version);
        }
    }

    #[cfg(target_os = "linux")]
    {
        linux::install(&ref_name)?;
    }

    Ok(())
}

/// Linux: the release ships a prebuilt bundle (rust/cef/package-linux.sh:
/// CEF runtime + wick-renderer + wick-helper, built on glibc 2.31), which
/// unpacks into <wick-home>/cef without root. CEF's own system libraries
/// (nss, gtk-adjacent X11 libs, alsa...) come from the distro, so after
/// installing we list any that are missing and how to get them.
#[cfg(target_os = "linux")]
mod linux {
    use anyhow::{bail, Context, Result};
    use std::path::Path;
    use std::process::{Command, Stdio};

    fn quiet(cmd: &mut Command) -> &mut Command {
        cmd.stdin(Stdio::null()).stdout(Stdio::from(std::io::stderr()))
    }

    pub fn install(ref_name: &str) -> Result<()> {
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
        let home = crate::analytics::wick_home();
        std::fs::create_dir_all(&home)?;
        let tmp = home.join(format!(".cef-download-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp)?;
        let result = fetch_and_unpack(&base, &name, &tmp, &home);
        let _ = std::fs::remove_dir_all(&tmp);
        result?;
        say!("CEF renderer installed in {}.", home.join("cef").display());
        report_missing_libs(&home.join("cef").join("libcef.so"));
        Ok(())
    }

    fn fetch_and_unpack(base: &str, name: &str, tmp: &Path, home: &Path) -> Result<()> {
        let tarball = tmp.join(name);
        say!("Downloading the CEF renderer (~130 MB)...");
        let ok = quiet(Command::new("curl").args(["-fL", "--progress-bar", "-o"]).arg(&tarball)
            .arg(format!("{base}/{name}")))
            .status()
            .context("running curl")?
            .success();
        if !ok {
            bail!("downloading {base}/{name} failed");
        }
        let want = Command::new("curl")
            .args(["-fsSL", &format!("{base}/{name}.sha256")])
            .stdin(Stdio::null())
            .output()
            .context("running curl")?;
        let want = String::from_utf8_lossy(&want.stdout).split_whitespace().next().unwrap_or("").to_string();
        let got = Command::new("sha256sum").arg(&tarball).stdin(Stdio::null()).output()
            .context("running sha256sum")?;
        let got = String::from_utf8_lossy(&got.stdout).split_whitespace().next().unwrap_or("").to_string();
        if want.len() != 64 || got != want {
            bail!("checksum mismatch for {name} (expected {want:?}, got {got:?})");
        }
        let ok = quiet(Command::new("tar").arg("xzf").arg(&tarball).arg("-C").arg(tmp))
            .status()
            .context("running tar")?
            .success();
        if !ok || !tmp.join("cef").join("wick-renderer").is_file() {
            bail!("{name} did not unpack to a cef/ directory with wick-renderer");
        }
        // Swap the new directory in; an older install moves aside first.
        let dest = home.join("cef");
        let old = home.join(format!(".cef-old-{}", std::process::id()));
        if dest.exists() {
            std::fs::rename(&dest, &old)?;
        }
        std::fs::rename(tmp.join("cef"), &dest)?;
        let _ = std::fs::remove_dir_all(&old);
        Ok(())
    }

    /// Package names for each library libcef.so needs: Debian/Ubuntu
    /// candidates in order (Ubuntu 24.04 renamed some with a t64 suffix),
    /// then the Fedora/RHEL name.
    const PACKAGES: &[(&str, &[&str], &str)] = &[
        ("libglib-2.0.so.0", &["libglib2.0-0t64", "libglib2.0-0"], "glib2"),
        ("libgobject-2.0.so.0", &["libglib2.0-0t64", "libglib2.0-0"], "glib2"),
        ("libgio-2.0.so.0", &["libglib2.0-0t64", "libglib2.0-0"], "glib2"),
        ("libnspr4.so", &["libnspr4"], "nspr"),
        ("libnss3.so", &["libnss3"], "nss"),
        ("libnssutil3.so", &["libnss3"], "nss-util"),
        ("libsmime3.so", &["libnss3"], "nss"),
        ("libdbus-1.so.3", &["libdbus-1-3"], "dbus-libs"),
        ("libatk-1.0.so.0", &["libatk1.0-0t64", "libatk1.0-0"], "atk"),
        ("libatk-bridge-2.0.so.0", &["libatk-bridge2.0-0t64", "libatk-bridge2.0-0"], "at-spi2-atk"),
        ("libatspi.so.0", &["libatspi2.0-0t64", "libatspi2.0-0"], "at-spi2-core"),
        ("libcups.so.2", &["libcups2t64", "libcups2"], "cups-libs"),
        ("libX11.so.6", &["libx11-6"], "libX11"),
        ("libXcomposite.so.1", &["libxcomposite1"], "libXcomposite"),
        ("libXdamage.so.1", &["libxdamage1"], "libXdamage"),
        ("libXext.so.6", &["libxext6"], "libXext"),
        ("libXfixes.so.3", &["libxfixes3"], "libXfixes"),
        ("libXrandr.so.2", &["libxrandr2"], "libXrandr"),
        ("libxcb.so.1", &["libxcb1"], "libxcb"),
        ("libxkbcommon.so.0", &["libxkbcommon0"], "libxkbcommon"),
        ("libgbm.so.1", &["libgbm1"], "mesa-libgbm"),
        ("libexpat.so.1", &["libexpat1"], "expat"),
        ("libcairo.so.2", &["libcairo2"], "cairo"),
        ("libpango-1.0.so.0", &["libpango-1.0-0"], "pango"),
        ("libudev.so.1", &["libudev1"], "systemd-libs"),
        ("libasound.so.2", &["libasound2t64", "libasound2"], "alsa-lib"),
    ];

    fn has(cmd: &str) -> bool {
        Command::new("sh").args(["-c", &format!("command -v {cmd}")]).stdin(Stdio::null())
            .stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
    }

    /// The first candidate apt knows a real (non-virtual) package for.
    fn apt_pick<'a>(candidates: &[&'a str]) -> &'a str {
        for c in candidates {
            let out = Command::new("apt-cache").args(["show", "--no-all-versions", c])
                .stdin(Stdio::null()).stderr(Stdio::null()).output();
            if out.is_ok_and(|o| o.status.success() && !o.stdout.is_empty()) {
                return c;
            }
        }
        candidates[candidates.len() - 1]
    }

    fn report_missing_libs(libcef: &Path) {
        let Ok(out) = Command::new("ldd").arg(libcef).stdin(Stdio::null()).output() else { return };
        let mut missing: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| l.contains("not found"))
            .filter_map(|l| l.split_whitespace().next().map(str::to_string))
            .collect();
        missing.sort();
        missing.dedup();
        if missing.is_empty() {
            return;
        }
        say!("CEF needs these system libraries, which are missing: {}", missing.join(" "));
        let apt = has("apt-get");
        let dnf = !apt && has("dnf");
        let mut pkgs: Vec<String> = Vec::new();
        let mut unknown: Vec<String> = Vec::new();
        for lib in &missing {
            match PACKAGES.iter().find(|(l, _, _)| l == lib) {
                Some((_, debs, _)) if apt => pkgs.push(apt_pick(debs).to_string()),
                Some((_, _, rpm)) if dnf => pkgs.push(rpm.to_string()),
                _ => unknown.push(lib.clone()),
            }
        }
        pkgs.sort();
        pkgs.dedup();
        if !pkgs.is_empty() {
            let tool = if apt { "apt-get install -y" } else { "dnf install -y" };
            say!("Install them with:\n  sudo {tool} {}", pkgs.join(" "));
        }
        if !unknown.is_empty() {
            say!("Install the packages that provide: {}", unknown.join(" "));
        }
    }
}

/// Show CEF renderer install status.
pub async fn status() -> Result<()> {
    if crate::cef::is_available() {
        println!("Wick: unified open source (MIT)");
        println!("CEF renderer: installed");
    } else {
        println!("Wick: unified open source (MIT)");
        println!("CEF renderer: not installed");
        println!("  Run: wick install cef");
    }
    Ok(())
}

/// Legacy key loader — kept for compatibility with code that still
/// references WICK_KEY (e.g. the tunnel/release endpoints). No-op
/// for typical users now.
pub fn load_key() -> Option<String> {
    std::env::var("WICK_KEY").ok().filter(|s| !s.is_empty())
}
