//! CEF renderer installer (formerly "Pro activate").
//! Wick is now fully unified — CEF + stealth + auto-CAPTCHA are all free.
//! This module just installs the CEF runtime on demand since it's ~200MB.

use anyhow::Result;

// Progress goes to stderr: during `wick serve --mcp`, stdout is the
// JSON-RPC channel.

/// Install the CEF renderer (JS rendering + stealth patches).
/// Previously called "pro activate" — kept under the pro subcommand
/// for backward compatibility, but Wick is fully open source now.
pub async fn activate(_legacy_key: Option<String>) -> Result<()> {
    if crate::cef::is_available() {
        eprintln!("CEF renderer already installed.");
        return Ok(());
    }

    eprintln!("Installing CEF renderer (~200 MB download)...");

    // Pin the install script + fetched source files to the same wick binary
    // version — avoids version skew between the binary, the installer, and
    // the CEF renderer sources built from main.
    let version = env!("CARGO_PKG_VERSION");
    let ref_name = format!("v{}", version);

    #[cfg(target_os = "macos")]
    {
        let script_url = format!(
            "https://raw.githubusercontent.com/wickproject/wick/{}/scripts/install-cef-mac.sh",
            ref_name
        );
        let status = std::process::Command::new("bash")
            .arg("-c")
            .arg(format!("curl -fsSL {} | WICK_VERSION={} bash", script_url, version))
            // `wick serve --mcp` speaks JSON-RPC over stdin/stdout, and this
            // can run mid-session (WICK_AUTO_INSTALL_CEF): keep the installer
            // off both.
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::from(std::io::stderr()))
            .status()?;
        if !status.success() {
            eprintln!("Auto-install failed. Run manually:");
            eprintln!("  curl -fsSL {} | WICK_VERSION={} bash", script_url, version);
        }
    }

    #[cfg(target_os = "linux")]
    {
        let script_url = format!(
            "https://raw.githubusercontent.com/wickproject/wick/{}/scripts/install-cef-linux.sh",
            ref_name
        );
        eprintln!("Run this to install the CEF renderer:");
        eprintln!("  curl -fsSL {} | sudo WICK_VERSION={} -E bash", script_url, version);
    }

    Ok(())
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
