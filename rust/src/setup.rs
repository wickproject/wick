use anyhow::Result;
use std::path::PathBuf;
use std::process::Command;

/// The command MCP clients should run to start Wick's MCP server.
struct McpCommand {
    command: String,
    args: Vec<String>,
}

/// Through the npm launcher (npm/bin/wick), register node plus the
/// launcher rather than this binary: the binary lives in a version-specific
/// directory that npm replaces on upgrade, and naming node explicitly works
/// for MCP clients started from the GUI, whose PATH often has no `node`.
/// The launcher passes both paths; otherwise (Homebrew, the Linux tarball,
/// a direct binary) register this binary.
fn mcp_command() -> Result<McpCommand> {
    let file = |name: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|p| p.is_file())
            .map(|p| p.to_string_lossy().into_owned())
    };
    let serve = ["serve".to_string(), "--mcp".to_string()];
    if let Some(launcher) = file("WICK_LAUNCHER") {
        // npx, pnpm dlx and bunx run packages from caches they clear.
        if ["/_npx/", "/dlx-", "/dlx/", "/bunx-"].iter().any(|m| launcher.contains(m)) {
            eprintln!(
                "warning: registering a launcher in a temporary package cache, which can be cleared. \
                 For a lasting setup, install wick-mcp globally with your package manager \
                 (npm install -g, pnpm add -g or bun add -g) and then run `wick setup`."
            );
        }
        // Without a usable node path, register the launcher itself (it has a
        // node shebang) rather than this version-specific binary.
        return Ok(match file("WICK_LAUNCHER_NODE") {
            Some(node) if std::path::Path::new(&node).is_absolute() => {
                let mut args = vec![launcher];
                args.extend(serve);
                McpCommand { command: node, args }
            }
            _ => McpCommand { command: launcher, args: serve.to_vec() },
        });
    }
    let exe = std::env::current_exe().map_err(|e| anyhow::anyhow!("find wick binary: {}", e))?;
    Ok(McpCommand { command: exe.to_string_lossy().into_owned(), args: serve.to_vec() })
}

pub async fn setup() -> Result<()> {
    let cmd = mcp_command()?;

    // Try claude CLI first
    if setup_claude_cli(&cmd).is_ok() {
        println!("Configured Wick for Claude Code (via claude mcp add)");
    } else {
        let mut configured = false;

        if setup_claude_json(&cmd).is_ok() {
            println!("Configured Wick for Claude Code (via ~/.claude.json)");
            configured = true;
        }

        if setup_cursor(&cmd).is_ok() {
            println!("Configured Wick for Cursor");
            configured = true;
        }

        if !configured {
            anyhow::bail!(
                "no MCP clients found — install Claude Code or Cursor, then run 'wick setup' again"
            );
        }
    }

    offer_renderer().await;

    println!();
    println!("Wick is ready. If it saves you time, a star helps:");
    println!("  https://github.com/wickproject/wick");

    Ok(())
}

/// What `wick setup` offers for the CEF renderer.
#[derive(Debug, PartialEq, Eq)]
enum RendererOffer {
    Install,
    Update,
}

/// The offer for this machine: install the renderer when it can be
/// installed here and isn't, update one `wick install cef` manages that
/// predates this release. Nothing for a renderer that's present but can't
/// start (`wick status` says why) or that's current.
fn renderer_offer(installable: bool, present: bool, outdated: bool) -> Option<RendererOffer> {
    match (installable, present, outdated) {
        (true, false, _) => Some(RendererOffer::Install),
        (true, true, true) => Some(RendererOffer::Update),
        _ => None,
    }
}

/// The question `wick setup` asks, or the hint it prints when it can't ask.
fn renderer_offer_text(offer: &RendererOffer, chrome: bool) -> String {
    match offer {
        RendererOffer::Install => {
            let meanwhile = if chrome {
                " Until then, Wick uses your Google Chrome for those pages."
            } else {
                ""
            };
            format!(
                "Wick's Chromium renderer reads pages that are blocked or need JavaScript \
                 (about a 130 MB download).{meanwhile}"
            )
        }
        RendererOffer::Update => "An update to Wick's Chromium renderer is available.".to_string(),
    }
}

/// Offer to install (or update) the CEF renderer: a question in a terminal,
/// a hint otherwise. Declining, or a failed install, doesn't fail setup.
async fn offer_renderer() {
    use std::io::IsTerminal;
    let present = crate::cef::renderer_present();
    let Some(offer) = renderer_offer(
        crate::pro::cef_installable(),
        present,
        crate::cef::renderer_outdated(),
    ) else {
        if present && !crate::cef::cef_available() {
            println!();
            println!("Wick's Chromium renderer is installed but can't start: run 'wick status' to see what it needs.");
        }
        return;
    };
    println!();
    println!("{}", renderer_offer_text(&offer, crate::chrome::is_available()));
    if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
        match offer {
            RendererOffer::Install => println!("Install it with: wick install cef"),
            RendererOffer::Update => println!("Update it with: wick install cef"),
        }
        return;
    }
    let question = match offer {
        RendererOffer::Install => "Install it now? [Y/n] ",
        RendererOffer::Update => "Update it now? [Y/n] ",
    };
    if !ask_yes(question) {
        println!("Skipped. Run 'wick install cef' any time.");
        return;
    }
    crate::analytics::ping("install_cef");
    crate::pro::CLI_INSTALL.store(true, std::sync::atomic::Ordering::Relaxed);
    if let Err(e) = crate::pro::activate(None).await {
        // On Linux the bundle can unpack and then need system libraries,
        // which the install has just listed with the command for them.
        if crate::cef::renderer_present() && !crate::cef::renderer_outdated() {
            println!("The renderer is installed, but needs the system libraries listed above.");
        } else {
            println!("The renderer didn't install: {e}");
            println!("Wick works without it. Try again with: wick install cef");
        }
    }
}

/// A yes/no question on the terminal: yes on Enter, no on end of input
/// (Ctrl-D, a closed stdin) or an error.
fn ask_yes(question: &str) -> bool {
    use std::io::Write;
    print!("{question}");
    let _ = std::io::stdout().flush();
    is_yes(&mut std::io::stdin().lock())
}

fn is_yes(input: &mut impl std::io::BufRead) -> bool {
    let mut line = String::new();
    match input.read_line(&mut line) {
        Ok(0) | Err(_) => false,
        Ok(_) => matches!(line.trim().to_ascii_lowercase().as_str(), "" | "y" | "yes"),
    }
}

fn setup_claude_cli(cmd: &McpCommand) -> Result<()> {
    let status = Command::new("claude")
        .args(["mcp", "add", "--transport", "stdio", "--scope", "user", "wick", "--"])
        .arg(&cmd.command)
        .args(&cmd.args)
        .status()?;
    if status.success() {
        Ok(())
    } else {
        anyhow::bail!("claude mcp add failed")
    }
}

fn setup_claude_json(cmd: &McpCommand) -> Result<()> {
    let home = home_dir()?;
    let config_path = home.join(".claude.json");

    let mut config: serde_json::Map<String, serde_json::Value> = if config_path.exists() {
        let data = std::fs::read_to_string(&config_path)?;
        serde_json::from_str(&data)
            .map_err(|e| anyhow::anyhow!("malformed JSON in {}: {}", config_path.display(), e))?
    } else {
        serde_json::Map::new()
    };

    let servers = config
        .entry("mcpServers")
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));

    if let Some(map) = servers.as_object_mut() {
        map.insert(
            "wick".to_string(),
            serde_json::json!({
                "command": cmd.command,
                "args": cmd.args
            }),
        );
    }

    let json = serde_json::to_string_pretty(&config)?;
    std::fs::write(&config_path, json)?;
    Ok(())
}

fn setup_cursor(cmd: &McpCommand) -> Result<()> {
    let home = home_dir()?;
    let config_dir = home.join(".cursor");

    if !config_dir.exists() {
        anyhow::bail!("cursor config directory not found");
    }

    let config_path = config_dir.join("mcp.json");

    let mut config: serde_json::Map<String, serde_json::Value> = if config_path.exists() {
        let data = std::fs::read_to_string(&config_path)?;
        serde_json::from_str(&data)
            .map_err(|e| anyhow::anyhow!("malformed JSON in {}: {}", config_path.display(), e))?
    } else {
        serde_json::Map::new()
    };

    let servers = config
        .entry("mcpServers")
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));

    if let Some(map) = servers.as_object_mut() {
        map.insert(
            "wick".to_string(),
            serde_json::json!({
                "command": cmd.command,
                "args": cmd.args
            }),
        );
    }

    let json = serde_json::to_string_pretty(&config)?;
    std::fs::write(&config_path, json)?;
    Ok(())
}

fn home_dir() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("cannot determine home directory"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offers_the_renderer_only_where_it_helps() {
        assert_eq!(renderer_offer(true, false, false), Some(RendererOffer::Install));
        assert_eq!(renderer_offer(true, true, true), Some(RendererOffer::Update));
        // Current, or present but unable to start: nothing to offer.
        assert_eq!(renderer_offer(true, true, false), None);
        // No prebuilt renderer for this platform.
        assert_eq!(renderer_offer(false, false, false), None);
    }

    #[test]
    fn enter_is_yes_but_end_of_input_is_no() {
        let answer = |s: &str| is_yes(&mut std::io::Cursor::new(s.as_bytes()));
        assert!(answer("\n"));
        assert!(answer("Y\n"));
        assert!(answer("yes\n"));
        assert!(!answer("n\n"));
        assert!(!answer("nope\n"));
        assert!(!answer(""));
    }

    #[test]
    fn the_install_offer_mentions_chrome_when_it_covers_meanwhile() {
        let with = renderer_offer_text(&RendererOffer::Install, true);
        assert!(with.contains("130 MB") && with.contains("Google Chrome"), "{with}");
        assert!(!renderer_offer_text(&RendererOffer::Install, false).contains("Chrome"));
    }
}
