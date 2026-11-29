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

    say!("Installing CEF renderer (~200 MB download)...");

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
        let script_url = format!(
            "https://raw.githubusercontent.com/wickproject/wick/{}/scripts/install-cef-linux.sh",
            ref_name
        );
        say!("Run this to install the CEF renderer:");
        say!("  curl -fsSL {} | sudo WICK_VERSION={} -E bash", script_url, version);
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
