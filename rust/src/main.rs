mod analytics;
mod api;
mod captcha;
mod captcha_auto;
mod chrome;
mod cef;
mod crawl;
#[cfg(feature = "cronet")]
mod cronet;
mod document;
mod download;
mod engine;
mod geo_proxy;
mod media;
mod extract;
mod fetch;
mod mcp;
mod pro;
mod robots;
mod search;
mod session;
mod setup;
mod site_cache;
mod site_rules;
mod update;
mod waf_token;

use anyhow::Result;
use clap::{Parser, Subcommand};
use rmcp::{ServiceExt, transport::stdio};

#[derive(Parser)]
#[command(name = "wick", about = "Browser-grade web access for AI agents")]
struct Cli {
    /// SOCKS5 proxy for residential IP tunneling (e.g., socks5://localhost:1080)
    /// Also reads from WICK_PROXY environment variable.
    #[arg(long, global = true, env = "WICK_PROXY")]
    proxy: Option<String>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Start the Wick daemon
    Serve {
        /// Run as MCP server on stdio
        #[arg(long)]
        mcp: bool,
        /// Run as local HTTP API server
        #[arg(long)]
        api: bool,
        /// Port for API server (default 8090)
        #[arg(long, default_value = "8090")]
        port: u16,
    },
    /// Fetch a URL and print content to stdout
    Fetch {
        /// The URL to fetch
        url: String,
        /// Output format: markdown (default), html, text, or raw (binary
        /// passthrough — for PDFs / images / archives. Refuses to write to
        /// a TTY; redirect to a file: `wick fetch --format raw URL > out.pdf`)
        #[arg(long, default_value = "markdown")]
        format: String,
        /// Render mode: auto (default — Cronet + adaptive CEF escalation),
        /// cef (force full Chromium with JS execution), or cronet (force
        /// network-only). Use --render cef for known JS-heavy SPAs.
        #[arg(long, default_value = "auto")]
        render: String,
        /// CSS selector to wait for before capturing the DOM. Only applies
        /// when CEF runs. Useful for SPAs that lazy-load content (e.g.
        /// '[data-testid="primaryColumn"]' for X timelines).
        #[arg(long)]
        wait_for_selector: Option<String>,
        /// Ignore robots.txt restrictions
        #[arg(long)]
        no_robots: bool,
        /// Keep the whole page instead of only its main content
        #[arg(long)]
        full_page: bool,
        /// Emit one structured JSON line ({url, status_code, timing_ms,
        /// content_bytes, title}) instead of page content. content_bytes is
        /// the extracted-content size (a block/challenge shell extracts to
        /// near nothing). Used by the self-improvement probe harness to judge
        /// per-strategy success (forced --render + --proxy) deterministically.
        #[arg(long)]
        json: bool,
    },
    /// Search the web and print results
    Search {
        /// Search query
        query: String,
        /// Number of results (default 5)
        #[arg(short, long, default_value = "5")]
        num: usize,
    },
    /// Crawl a website and return content from multiple pages
    Crawl {
        /// Starting URL to crawl from
        url: String,
        /// Maximum link depth (default 2)
        #[arg(short, long, default_value = "2")]
        depth: u32,
        /// Maximum number of pages (default 10)
        #[arg(short = 'n', long, default_value = "10")]
        max_pages: u32,
        /// Only crawl paths starting with this prefix
        #[arg(long)]
        path_filter: Option<String>,
        /// Ignore robots.txt restrictions
        #[arg(long)]
        no_robots: bool,
        /// Keep each whole page instead of only its main content
        #[arg(long)]
        full_page: bool,
    },
    /// Discover all URLs on a website
    Map {
        /// Starting URL to map
        url: String,
        /// Maximum URLs to discover (default 100)
        #[arg(short = 'n', long, default_value = "100")]
        limit: u32,
        /// Skip sitemap.xml check
        #[arg(long)]
        no_sitemap: bool,
        /// Only include paths starting with this prefix
        #[arg(long)]
        path_filter: Option<String>,
        /// Ignore robots.txt restrictions
        #[arg(long)]
        no_robots: bool,
    },
    /// Download media (video/audio) from a URL
    Download {
        /// The URL containing media to download
        url: String,
        /// Output directory (default: current directory)
        #[arg(short, long)]
        output: Option<String>,
        /// Just show info, don't download
        #[arg(long)]
        info: bool,
    },
    /// Auto-configure MCP clients (Claude Code, Cursor)
    Setup,
    /// Install additional components (e.g. CEF renderer)
    Install {
        #[command(subcommand)]
        what: InstallWhat,
    },
    /// Show component install status
    Status,
    /// [Deprecated] Manage Pro subscription — Wick is now fully open source
    #[command(hide = true)]
    Pro {
        #[command(subcommand)]
        action: ProAction,
    },
    /// Print version information
    Version,
}

#[derive(Subcommand)]
enum InstallWhat {
    /// Install the CEF renderer (JS rendering + stealth patches, about a 130 MB download)
    Cef,
}

#[derive(Subcommand)]
enum ProAction {
    /// Install CEF renderer (formerly Pro activate)
    Activate {
        #[arg(long)]
        key: Option<String>,
    },
    /// Show install status (formerly Pro status)
    Status,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    let proxy = cli.proxy.as_deref();
    // Record the resolved proxy so the connectivity probe
    // (fetch::connectivity_ok) routes the same way real fetches do — clap
    // fills this from a `--proxy` CLI arg without exporting WICK_PROXY, so a
    // proxied-only host would otherwise probe direct and misclassify a site
    // failure as "offline". Recorded in a OnceLock rather than mutated into
    // process env, which is unsound under the multi-thread Tokio runtime.
    fetch::set_proxy(proxy);

    match cli.command {
        Command::Serve { mcp: true, .. } => {
            tracing_subscriber::fmt()
                .with_env_filter(
                    tracing_subscriber::EnvFilter::from_default_env()
                        .add_directive(tracing::Level::WARN.into()),
                )
                .with_writer(std::io::stderr)
                .with_ansi(false)
                .init();

            analytics::set_mode("mcp");
            update::refresh_in_background();
            let server = mcp::WickServer::new(proxy)?;
            let service = server
                .serve(stdio())
                .await
                .inspect_err(|e| tracing::error!("serving error: {:?}", e))?;

            service.waiting().await?;
            Ok(())
        }
        Command::Serve { api: true, port, .. } => {
            tracing_subscriber::fmt()
                .with_env_filter(
                    tracing_subscriber::EnvFilter::from_default_env()
                        .add_directive(tracing::Level::INFO.into()),
                )
                .init();

            analytics::set_mode("api");
            analytics::ping("api");
            api::serve(port, proxy).await
        }
        Command::Serve { .. } => {
            anyhow::bail!("specify --mcp or --api mode. Example: wick serve --api");
        }
        Command::Fetch {
            url,
            format,
            render,
            wait_for_selector,
            no_robots,
            full_page,
            json,
        } => {
            let client = engine::Client::new(proxy)?;
            let parsed_format = extract::Format::from_str(&format);
            let render_mode = fetch::RenderMode::from_str(&render);
            let selector = wait_for_selector.as_deref();

            // Raw format: skip extraction, write response bytes straight
            // to stdout. Used for PDFs, images, archives — anything where
            // markdown conversion would corrupt the payload.
            if parsed_format == extract::Format::Raw {
                use std::io::{IsTerminal, Write};
                if std::io::stdout().is_terminal() {
                    anyhow::bail!(
                        "refusing to write raw bytes to a terminal (would mangle output). \
                         Redirect to a file (`> out.pdf`) or pipe to another program."
                    );
                }
                let result = fetch::fetch_raw(&client, &url, !no_robots).await?;
                eprintln!(
                    "Status: {} | Time: {}ms | Bytes: {}",
                    result.status_code, result.timing_ms, result.bytes.len()
                );
                std::io::stdout().write_all(&result.bytes)?;
                return Ok(());
            }

            let result = fetch::fetch(
                &client,
                &url,
                parsed_format,
                !no_robots,
                render_mode,
                selector,
                // The probe harness's content_bytes is a whole-page signal.
                !full_page && !json,
            )
            .await?;

            if json {
                // One JSON line; success is judged by the harness from
                // status_code + bytes. Content is intentionally omitted (the
                // harness only needs the outcome, not the page).
                let out = serde_json::json!({
                    "url": result.url,
                    "status_code": result.status_code,
                    "timing_ms": result.timing_ms,
                    // Size of the EXTRACTED content (default markdown), not the
                    // raw HTML — this is the harness's "did we get usable
                    // content" signal: a challenge/JS shell extracts to near
                    // nothing, so a small content_bytes flags a block.
                    "content_bytes": result.content.len(),
                    "title": result.title,
                });
                println!("{}", out);
                return Ok(());
            }
            if let Some(title) = &result.title {
                eprintln!("Title: {}", title);
            }
            eprintln!("Status: {} | Time: {}ms\n", result.status_code, result.timing_ms);
            print!("{}", result.content);
            Ok(())
        }
        Command::Crawl {
            url,
            depth,
            max_pages,
            path_filter,
            no_robots,
            full_page,
        } => {
            let client = engine::Client::new(proxy)?;
            let options = crawl::CrawlOptions {
                max_depth: depth.min(5),
                max_pages: max_pages.min(50),
                format: extract::Format::Markdown,
                respect_robots: !no_robots,
                path_filter,
                main_content: !full_page,
            };
            let result = crawl::crawl(&client, &url, options).await?;
            let host = url::Url::parse(&url)
                .ok()
                .and_then(|u| u.host_str().map(|s| s.to_string()))
                .unwrap_or_else(|| url.clone());
            eprintln!("Crawled {} pages in {:.1}s\n", result.pages.len(), result.timing_ms as f64 / 1000.0);
            print!("{}", crawl::format_crawl_output(&result, &host));
            Ok(())
        }
        Command::Map {
            url,
            limit,
            no_sitemap,
            path_filter,
            no_robots,
        } => {
            let client = engine::Client::new(proxy)?;
            let options = crawl::MapOptions {
                limit: limit.min(5000),
                use_sitemap: !no_sitemap,
                respect_robots: !no_robots,
                path_filter,
            };
            let result = crawl::map(&client, &url, options).await?;
            let host = url::Url::parse(&url)
                .ok()
                .and_then(|u| u.host_str().map(|s| s.to_string()))
                .unwrap_or_else(|| url.clone());
            eprintln!("Found {} URLs in {:.1}s\n", result.urls.len(), result.timing_ms as f64 / 1000.0);
            print!("{}", crawl::format_map_output(&result, &host));
            Ok(())
        }
        Command::Search { query, num } => {
            let client = engine::Client::new(proxy)?;
            let results = search::search(&client, &query, num).await?;
            println!("{}", search::format_results(&results));
            Ok(())
        }
        Command::Download { url, output, info } => {
            if info {
                let vi = download::info(&url).await?;
                println!("Title: {}", vi.title);
                if let Some(dur) = vi.duration_secs {
                    let mins = dur as u64 / 60;
                    let secs = dur as u64 % 60;
                    println!("Duration: {}:{:02}", mins, secs);
                }
                println!("Format: {}", vi.format);
                println!("Size: {}", vi.size_approx);
            } else {
                let result = download::download(&url, output.as_deref()).await?;
                println!("Downloaded: {}", result.path);
                println!("Size: {:.1} MB", result.size_mb);
            }
            Ok(())
        }
        Command::Setup => {
            analytics::ping("install");
            setup::setup().await
        }
        Command::Install { what } => match what {
            InstallWhat::Cef => {
                analytics::ping("install_cef");
                pro::CLI_INSTALL.store(true, std::sync::atomic::Ordering::Relaxed);
                pro::activate(None).await
            }
        },
        Command::Status => {
            pro::CLI_INSTALL.store(true, std::sync::atomic::Ordering::Relaxed);
            pro::status().await
        }
        Command::Pro { action } => match action {
            ProAction::Activate { key } => {
                pro::CLI_INSTALL.store(true, std::sync::atomic::Ordering::Relaxed);
                pro::activate(key).await
            }
            ProAction::Status => {
                pro::CLI_INSTALL.store(true, std::sync::atomic::Ordering::Relaxed);
                pro::status().await
            }
        },
        Command::Version => {
            let cef_status = cef::version_suffix();
            println!("wick {}{} (rust)", env!("CARGO_PKG_VERSION"), cef_status);
            if let Some(n) = update::notice() {
                eprintln!("{n}");
            }
            Ok(())
        }
    }
}
