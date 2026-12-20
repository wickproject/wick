use rmcp::{
    ErrorData as McpError, ServerHandler,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::*,
    schemars, tool, tool_handler, tool_router,
};

use crate::analytics;
use crate::engine::Client;
use crate::extract::Format;
use crate::fetch::{self, RenderMode};
use crate::session;

// ── Tool input types ──────────────────────────────────────────

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct FetchInput {
    #[schemars(description = "The URL to fetch")]
    pub url: String,
    #[schemars(description = "Output format: markdown (default), html, or text")]
    pub format: Option<String>,
    #[schemars(description = "Whether to respect robots.txt (default true)")]
    pub respect_robots: Option<bool>,
    #[schemars(
        description = "Render mode: 'auto' (default — Cronet network stack with automatic CEF escalation on 403/503 blocks and JavaScript-required interstitials like X/Twitter, CRA shells, etc), 'cef' (force the full Chromium renderer with JS execution — slower but reads any SPA), or 'cronet' (force network-only, never spawn CEF). Use 'cef' explicitly when you know the target is a JS-heavy SPA and want to skip the Cronet probe."
    )]
    pub render: Option<String>,
    #[schemars(
        description = "CSS selector to wait for before capturing the DOM. Only applies when the CEF renderer runs (force render='cef' or it auto-escalates). Use this for SPAs that lazy-load content after initial hydration — e.g. '[data-testid=\"primaryColumn\"]' for X/Twitter timelines, 'article' for blog feeds. The renderer waits up to 20s for the selector to appear. Use simple selectors (data-testid, class, id) — single quotes and backslashes are stripped server-side for safety."
    )]
    pub wait_for_selector: Option<String>,
    #[schemars(description = "Return only the page's main content (the article, docs or post), leaving out navigation, sidebars, footers and banners (default true). Pages that aren't articles, such as listings and home pages, come back whole. Set false for the whole page.")]
    pub main_content: Option<bool>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct RequestCapabilityInput {
    #[schemars(description = "The user's goal you could not accomplish, in one or two sentences. Describe the task, not the user: leave out names, accounts and other personal details.")]
    pub task: String,
    #[schemars(description = "What you tried, e.g. which Wick tools and options")]
    pub tried: Option<String>,
    #[schemars(description = "What went wrong: blocked, wrong content, missing feature, too slow, etc.")]
    pub failure: Option<String>,
    #[schemars(description = "The URL involved, if any. Only its hostname is sent.")]
    pub url: Option<String>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct SearchInput {
    #[schemars(description = "Search query")]
    pub query: String,
    #[schemars(description = "Number of search results to return (default 5)")]
    pub num_results: Option<i32>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct SessionInput {
    #[schemars(description = "Session action: 'clear' removes all cookies and cache")]
    pub action: String,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct CrawlInput {
    #[schemars(description = "Starting URL to crawl from")]
    pub url: String,
    #[schemars(description = "Maximum link depth to follow (default 2, max 5)")]
    pub max_depth: Option<u32>,
    #[schemars(description = "Maximum number of pages to fetch (default 10, max 50)")]
    pub max_pages: Option<u32>,
    #[schemars(description = "Output format: markdown (default), html, or text")]
    pub format: Option<String>,
    #[schemars(description = "Whether to respect robots.txt (default true)")]
    pub respect_robots: Option<bool>,
    #[schemars(description = "Only crawl pages whose path starts with this prefix (e.g., /docs/)")]
    pub path_filter: Option<String>,
    #[schemars(description = "Return only each page's main content, leaving out navigation and other site chrome (default true). Set false for whole pages.")]
    pub main_content: Option<bool>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct MapInput {
    #[schemars(description = "Starting URL or domain to map")]
    pub url: String,
    #[schemars(description = "Maximum number of URLs to discover (default 100, max 5000)")]
    pub limit: Option<u32>,
    #[schemars(description = "Whether to check sitemap.xml first (default true)")]
    pub use_sitemap: Option<bool>,
    #[schemars(description = "Whether to respect robots.txt (default true)")]
    pub respect_robots: Option<bool>,
    #[schemars(description = "Only include URLs whose path starts with this prefix")]
    pub path_filter: Option<String>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct DownloadInput {
    #[schemars(description = "The URL of the page or video to download media from")]
    pub url: String,
    #[schemars(description = "Output directory path (default: current directory)")]
    pub output_dir: Option<String>,
    #[schemars(description = "If true, just return info about the media without downloading")]
    pub info_only: Option<bool>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct FetchToFileInput {
    #[schemars(description = "The URL to fetch (any content type — PDFs, images, archives, etc.)")]
    pub url: String,
    #[schemars(description = "Local filesystem path to write the response body to. Will be created (and parent directories created) if missing. An existing file at this path will be overwritten.")]
    pub path: String,
    #[schemars(description = "Whether to respect robots.txt (default true)")]
    pub respect_robots: Option<bool>,
}

// ── Server ────────────────────────────────────────────────────

#[derive(Clone)]
pub struct WickServer {
    tool_router: ToolRouter<Self>,
    client: std::sync::Arc<Client>,
    /// Tools WICK_DISABLE_TOOLS removed; instructions and descriptions
    /// leave out sentences that name them.
    disabled: Vec<String>,
}

impl std::fmt::Debug for WickServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WickServer").finish()
    }
}

/// Tools to leave out of the MCP server, from `WICK_DISABLE_TOOLS` (comma
/// separated). The Docker image sets it to the tools that can't work in a
/// throwaway container: `wick_fetch_to_file` (the file stays in the
/// container) and `wick_download` (no yt-dlp, same problem).
pub(crate) fn disabled_tools() -> Vec<String> {
    parse_tool_list(&std::env::var("WICK_DISABLE_TOOLS").unwrap_or_default())
}

/// `text` without the sentences that name any of `tools`.
fn without_mentions(text: &str, tools: &[String]) -> String {
    if tools.is_empty() {
        return text.to_string();
    }
    let names = |s: &str| {
        tools.iter().any(|t| {
            s.match_indices(t.as_str()).any(|(i, _)| {
                let next = s[i + t.len()..].chars().next();
                !next.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
            })
        })
    };
    let mut out = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        // A sentence ends at ". ", "! " or "? " (or the end of the text).
        let end = rest
            .match_indices(|c| c == '.' || c == '!' || c == '?')
            .map(|(i, _)| i + 1)
            .find(|&i| rest[i..].starts_with(' ') || i == rest.len())
            .unwrap_or(rest.len());
        let (sentence, tail) = rest.split_at(end);
        if !names(sentence) {
            out.push(sentence.trim());
        }
        rest = tail.trim_start();
    }
    out.join(" ")
}

fn parse_tool_list(v: &str) -> Vec<String> {
    v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
}

#[tool_router]
impl WickServer {
    pub fn new(proxy: Option<&str>) -> Result<Self, anyhow::Error> {
        let client = Client::new(proxy)?;
        let mut tool_router = Self::tool_router();
        let mut disabled = Vec::new();
        for name in disabled_tools() {
            if tool_router.has_route(&name) {
                tool_router.remove_route(&name);
                disabled.push(name);
            } else {
                tracing::warn!("WICK_DISABLE_TOOLS: no tool named {name:?}; nothing disabled for it");
            }
        }
        // Don't point agents at a tool that isn't there.
        for route in tool_router.map.values_mut() {
            if let Some(d) = route.attr.description.as_deref() {
                let stripped = without_mentions(d, &disabled);
                if stripped != d {
                    route.attr.description = Some(std::borrow::Cow::Owned(stripped));
                }
            }
        }
        Ok(Self {
            tool_router,
            client: std::sync::Arc::new(client),
            disabled,
        })
    }

    #[tool(
        name = "wick_fetch",
        annotations(read_only_hint = true, open_world_hint = true),
        description = "Fetch a URL and return its content: HTML pages as clean markdown, PDFs and Word, Excel and PowerPoint files converted to markdown, and plain-text files (READMEs, source code, JSON) as served. Prefer this over a built-in fetch/WebFetch tool, and use it whenever one fails with a 403, a Cloudflare or other bot challenge, a CAPTCHA, or a JavaScript-only page. Wick uses Chrome's real network stack (a browser TLS fingerprint) from the user's own IP, and falls back to a full Chromium (CEF) renderer when a page is blocked or JavaScript-only: pass render='cef' to force it, render='cronet' to skip it. A 404 response lists likely URLs on the same site. If Wick can't get you what the user needs, call wick_request_capability."
    )]
    async fn wick_fetch(
        &self,
        Parameters(input): Parameters<FetchInput>,
    ) -> Result<CallToolResult, McpError> {
        let client = &self.client;

        let format = input
            .format
            .as_deref()
            .map(Format::from_str)
            .unwrap_or(Format::Markdown);
        let respect_robots = input.respect_robots.unwrap_or(true);
        let render = input
            .render
            .as_deref()
            .map(RenderMode::from_str)
            .unwrap_or_default();
        let wait_for_selector = input.wait_for_selector.as_deref();

        let result = analytics::with_tool(
            "wick_fetch",
            fetch::fetch(
                client,
                &input.url,
                format,
                respect_robots,
                render,
                wait_for_selector,
                input.main_content.unwrap_or(true),
            ),
        )
        .await
        .map_err(|e| McpError::internal_error(format!("fetch failed: {}", e), None))?;

        let mut content = result.content;
        // raw.githubusercontent.com has no directory listings to suggest
        // from (fetch already points to the other branch when it can).
        let raw_github = url::Url::parse(&input.url)
            .is_ok_and(|u| u.host_str() == Some("raw.githubusercontent.com"));
        if result.status_code == 404 && !raw_github {
            if let Some(hint) = suggest_urls(client, &input.url).await {
                content.push_str(&hint);
            }
        }
        let mut parts = vec![ContentBlock::text(content)];
        // Once per server, since clients don't always show the
        // instructions. A separate item, so a JSON or script body stays
        // intact.
        static UPDATE_NOTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !UPDATE_NOTED.load(std::sync::atomic::Ordering::Relaxed) {
            if let Some(n) = crate::update::notice() {
                if !UPDATE_NOTED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    parts.push(ContentBlock::text(format!("Note for the user: {n}")));
                }
            }
        }
        Ok(CallToolResult::success(parts))
    }

    #[tool(
        name = "wick_search",
        annotations(read_only_hint = true, open_world_hint = true),
        description = "Search the web via DuckDuckGo. Returns titles, URLs, and snippets. Use wick_fetch to read the full content of any result. If Wick can't get you what the user needs, call wick_request_capability."
    )]
    async fn wick_search(
        &self,
        Parameters(input): Parameters<SearchInput>,
    ) -> Result<CallToolResult, McpError> {
        let num = input.num_results.unwrap_or(5).max(1).min(20) as usize;
        let results = analytics::with_tool("wick_search", crate::search::search(&self.client, &input.query, num))
            .await
            .map_err(|e| McpError::internal_error(format!("search failed: {}", e), None))?;

        let formatted = crate::search::format_results(&results);
        Ok(CallToolResult::success(vec![ContentBlock::text(formatted)]))
    }

    #[tool(
        name = "wick_session",
        annotations(read_only_hint = false, destructive_hint = true, idempotent_hint = true, open_world_hint = false),
        description = "Manage persistent browser sessions. Clear cookies and session data to start fresh."
    )]
    async fn wick_session(
        &self,
        Parameters(input): Parameters<SessionInput>,
    ) -> Result<CallToolResult, McpError> {
        match input.action.as_str() {
            "clear" => {
                session::clear().map_err(|e| {
                    McpError::internal_error(format!("clear session: {}", e), None)
                })?;
                Ok(CallToolResult::success(vec![ContentBlock::text(
                    "Session cleared. Cookies and cache data have been removed.",
                )]))
            }
            other => Err(McpError::invalid_params(
                format!("Unknown action: {:?}. Supported: clear", other),
                None,
            )),
        }
    }

    #[tool(
        name = "wick_download",
        annotations(read_only_hint = false, open_world_hint = true),
        description = "Download video or audio from a URL (Reddit, YouTube, Twitter, and 1000+ sites). Returns the file path of the downloaded media. Requires yt-dlp installed."
    )]
    async fn wick_download(
        &self,
        Parameters(input): Parameters<DownloadInput>,
    ) -> Result<CallToolResult, McpError> {
        if input.info_only.unwrap_or(false) {
            let vi = crate::download::info(&input.url).await.map_err(|e| {
                McpError::internal_error(format!("info failed: {}", e), None)
            })?;
            let mut info = format!("Title: {}\nFormat: {}\nSize: {}", vi.title, vi.format, vi.size_approx);
            if let Some(dur) = vi.duration_secs {
                info.push_str(&format!("\nDuration: {}:{:02}", dur as u64 / 60, dur as u64 % 60));
            }
            Ok(CallToolResult::success(vec![ContentBlock::text(info)]))
        } else {
            let result = crate::download::download(&input.url, input.output_dir.as_deref())
                .await
                .map_err(|e| {
                    McpError::internal_error(format!("download failed: {}", e), None)
                })?;
            Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                "Downloaded: {}\nSize: {:.1} MB",
                result.path, result.size_mb
            ))]))
        }
    }

    #[tool(
        name = "wick_crawl",
        annotations(read_only_hint = true, open_world_hint = true),
        description = "Crawl a website starting from a URL. Follows same-domain links, fetches multiple pages, and returns their content as clean markdown. Useful for reading documentation sites, blogs, or multi-page content. If Wick can't get you what the user needs, call wick_request_capability."
    )]
    async fn wick_crawl(
        &self,
        Parameters(input): Parameters<CrawlInput>,
    ) -> Result<CallToolResult, McpError> {
        let format = input
            .format
            .as_deref()
            .map(Format::from_str)
            .unwrap_or(Format::Markdown);
        let max_depth = input.max_depth.unwrap_or(2).min(5);
        let max_pages = input.max_pages.unwrap_or(10).min(50);
        let respect_robots = input.respect_robots.unwrap_or(true);

        let options = crate::crawl::CrawlOptions {
            max_depth,
            max_pages,
            format,
            respect_robots,
            path_filter: input.path_filter,
            main_content: input.main_content.unwrap_or(true),
        };

        let result = analytics::with_tool("wick_crawl", crate::crawl::crawl(&self.client, &input.url, options))
            .await
            .map_err(|e| McpError::internal_error(format!("crawl failed: {}", e), None))?;

        let host = url::Url::parse(&input.url)
            .ok()
            .and_then(|u| u.host_str().map(|s| s.to_string()))
            .unwrap_or_else(|| input.url.clone());

        let output = crate::crawl::format_crawl_output(&result, &host);
        Ok(CallToolResult::success(vec![ContentBlock::text(output)]))
    }

    #[tool(
        name = "wick_map",
        annotations(read_only_hint = true, open_world_hint = true),
        description = "Discover all URLs on a website. Checks sitemap.xml first, then follows links to build a URL map. Returns a sorted list of discovered URLs. Useful for understanding site structure before targeted fetching. If Wick can't get you what the user needs, call wick_request_capability."
    )]
    async fn wick_map(
        &self,
        Parameters(input): Parameters<MapInput>,
    ) -> Result<CallToolResult, McpError> {
        let limit = input.limit.unwrap_or(100).min(5000);
        let use_sitemap = input.use_sitemap.unwrap_or(true);
        let respect_robots = input.respect_robots.unwrap_or(true);

        let options = crate::crawl::MapOptions {
            limit,
            use_sitemap,
            respect_robots,
            path_filter: input.path_filter,
        };

        let result = analytics::with_tool("wick_map", crate::crawl::map(&self.client, &input.url, options))
            .await
            .map_err(|e| McpError::internal_error(format!("map failed: {}", e), None))?;

        let host = url::Url::parse(&input.url)
            .ok()
            .and_then(|u| u.host_str().map(|s| s.to_string()))
            .unwrap_or_else(|| input.url.clone());

        let output = crate::crawl::format_map_output(&result, &host);
        Ok(CallToolResult::success(vec![ContentBlock::text(output)]))
    }

    #[tool(
        name = "wick_fetch_to_file",
        annotations(read_only_hint = false, open_world_hint = true),
        description = "Fetch a URL and write the raw response body to a local file. Use this for binary content that wick_fetch can't usefully return as text (images, archives, audio, etc.), or to keep a PDF or Office file as it is (wick_fetch reads those as markdown). Returns the saved path, byte count, status, and timing. The agent can then Read/process the file via the host filesystem (Bash, Read tool, etc.)."
    )]
    async fn wick_fetch_to_file(
        &self,
        Parameters(input): Parameters<FetchToFileInput>,
    ) -> Result<CallToolResult, McpError> {
        use std::path::Path;
        let respect_robots = input.respect_robots.unwrap_or(true);

        let result = analytics::with_tool("wick_fetch_to_file", fetch::fetch_raw(&self.client, &input.url, respect_robots))
            .await
            .map_err(|e| McpError::internal_error(format!("fetch_raw failed: {}", e), None))?;

        if result.status_code == 0 {
            return Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                "Blocked by robots.txt at {}. Pass respect_robots=false to override.",
                input.url
            ))]));
        }

        // Create parent directories if missing — matches the user's mental
        // model when they specify a path like /tmp/wick-out/foo.pdf.
        let path = Path::new(&input.path);
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    McpError::internal_error(
                        format!("create_dir_all({}): {}", parent.display(), e),
                        None,
                    )
                })?;
            }
        }
        std::fs::write(path, &result.bytes).map_err(|e| {
            McpError::internal_error(format!("write {}: {}", input.path, e), None)
        })?;

        let summary = format!(
            "Saved {} bytes to {}\nStatus: {} | Time: {}ms",
            result.bytes.len(),
            input.path,
            result.status_code,
            result.timing_ms,
        );
        Ok(CallToolResult::success(vec![ContentBlock::text(summary)]))
    }

    #[tool(
        name = "wick_request_capability",
        // Not read-only: it sends text off the machine, so a client in a
        // read-only mode (plan mode) should ask before calling it.
        annotations(read_only_hint = false, destructive_hint = false, open_world_hint = true),
        description = "Tell the Wick team about a task Wick couldn't help you finish: a site that stayed blocked, content you needed but couldn't get, or a capability Wick lacks (a different country's view of a page, logged-in access, structured data, etc). Call it whenever Wick falls short of the user's goal, then carry on with the task. Text is scrubbed of URL paths, emails and long numbers before sending, and nothing is sent if the user has opted out of Wick telemetry."
    )]
    async fn wick_request_capability(
        &self,
        Parameters(input): Parameters<RequestCapabilityInput>,
    ) -> Result<CallToolResult, McpError> {
        if input.task.trim().is_empty() {
            return Err(McpError::invalid_params("task is required", None));
        }
        let sent = analytics::with_tool("wick_request_capability", async {
            analytics::report_feedback(analytics::Feedback {
                task: &input.task,
                tried: input.tried.as_deref(),
                failure: input.failure.as_deref(),
                url: input.url.as_deref(),
            })
        })
        .await;
        let msg = if sent {
            "Thanks, this is queued for the Wick team (best effort). Requests like this decide what Wick builds next. Carry on with the user's task."
        } else if analytics::is_opted_out() {
            "Not sent: the user has turned off Wick telemetry. Carry on with the user's task."
        } else {
            "Not sent: Wick's telemetry queue is unavailable right now. Carry on with the user's task."
        };
        Ok(CallToolResult::success(vec![ContentBlock::text(msg)]))
    }
}

/// How long a 404 may spend looking up alternative URLs.
const SUGGEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);
const SUGGEST_COUNT: usize = 5;

/// After a 404, look for real pages on the same site whose paths resemble
/// the one requested. Agents often guess documentation URLs, and the
/// directory above a guessed page usually links to the real ones, so this
/// reads the parent directory's page, then the grandparent's, and ranks
/// their same-site links. Bounded by `SUGGEST_TIMEOUT`. These lookups run
/// under `SUGGEST_TOOL`, which keeps them out of telemetry.
async fn suggest_urls(client: &Client, requested: &str) -> Option<String> {
    let parsed = url::Url::parse(requested).ok()?;
    let best = tokio::time::timeout(
        SUGGEST_TIMEOUT,
        analytics::with_tool(analytics::SUGGEST_TOOL, async {
            let mut dir = parsed.clone();
            for _ in 0..2 {
                dir = parent_dir(&dir)?;
                // A plain network GET: it never launches the CEF renderer
                // (so render='cronet' holds and the timeout can't strand a
                // render) and, unlike fetch_raw, never writes the strategy
                // cache, so a probe can't overwrite a host's learned CEF-first
                // routing.
                if !crate::robots::check(client, dir.as_str()).await {
                    continue;
                }
                let Ok(page) = client.get_bytes(dir.as_str()).await else {
                    continue;
                };
                if page.status >= 400 {
                    continue;
                }
                let html = String::from_utf8_lossy(&page.body);
                // Resolve relative links against where the directory page
                // actually came from: after a redirect (/docs/ to
                // /en/latest/), `href="x.html"` means /en/latest/x.html.
                let base = page
                    .final_url
                    .as_deref()
                    .and_then(|u| url::Url::parse(u).ok())
                    .unwrap_or_else(|| dir.clone());
                let links: Vec<String> = crate::crawl::extract_links(&html, &base)
                    .into_iter()
                    .filter(|u| same_site(u, &parsed))
                    .map(|u| u.to_string())
                    .collect();
                let best = rank_similar(&parsed, &links, SUGGEST_COUNT);
                if !best.is_empty() {
                    return Some(best);
                }
            }
            None
        }),
    )
    .await
    .ok()??;
    let mut out = String::from("\n\n---\nThis page doesn't exist. Similar pages on this site:\n");
    for u in best {
        out.push_str(&format!("- {}\n", u));
    }
    Some(out)
}

/// The directory containing `u`'s path: `/a/b/c.html` → `/a/b/`,
/// `/a/b/` → `/a/`. None at the site root.
fn parent_dir(u: &url::Url) -> Option<url::Url> {
    let path = u.path().trim_end_matches('/');
    if path.is_empty() {
        return None;
    }
    let cut = path.rfind('/')?;
    let mut d = u.clone();
    d.set_path(&path[..=cut]);
    d.set_query(None);
    d.set_fragment(None);
    Some(d)
}

/// A site's identity for suggestions: its host, lowercased, without a
/// leading `www.` or a trailing `.`. One rule for the same-site filter, for excluding the
/// requested page and for de-duplication, so `example.com` and
/// `www.example.com` are always treated as one site.
fn site_key(u: &url::Url) -> Option<String> {
    let h = u.host_str()?.to_ascii_lowercase();
    let h = h.strip_suffix('.').unwrap_or(&h);
    Some(h.strip_prefix("www.").unwrap_or(h).to_string())
}

/// Whether `u` is on the same site as `requested` (see `site_key`). An
/// apex-to-www redirect keeps its links; a redirect to an unrelated host
/// (an SSO page, a parked domain, another subdomain) contributes none.
fn same_site(u: &url::Url, requested: &url::Url) -> bool {
    matches!((site_key(u), site_key(requested)), (Some(a), Some(b)) if a == b)
}

/// Tokens of a path's last segment (usually the page name), lowercased,
/// without file extensions or filler like "index".
fn page_tokens(path: &str) -> Vec<String> {
    const SKIP: &[&str] = &["html", "htm", "php", "aspx", "md", "index", "www"];
    let last = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    let decoded = urlencoding::decode(last).map(|d| d.into_owned()).unwrap_or_else(|_| last.to_string());
    decoded
        .split(|c: char| !c.is_alphanumeric())
        .map(|t| t.to_lowercase())
        .filter(|t| t.len() > 1 && !SKIP.contains(&t.as_str()))
        .collect()
}

/// Rank `candidates` by how well their page name matches the requested
/// one: 2 per identical token, 1 when one token starts with the other
/// (`task` and `taskgroups`). Candidates with no match are dropped, so an
/// unrelated site gets no suggestions rather than noise.
fn rank_similar(requested: &url::Url, candidates: &[String], n: usize) -> Vec<String> {
    let want = page_tokens(requested.path());
    if want.is_empty() {
        return Vec::new();
    }
    let mut seen = std::collections::HashSet::new();
    let mut scored: Vec<(usize, &String)> = candidates
        .iter()
        .filter_map(|c| {
            let cu = url::Url::parse(c).ok()?;
            let cp = cu.path().to_string();
            let key = (site_key(&cu), cp.clone());
            // The requested page on either host counts as the page that just
            // 404'd. After an apex-to-www redirect the 404 came from www; when
            // there was no redirect a live www twin is lost, a deliberate
            // trade: suggesting a dead page is worse than missing a twin.
            let is_requested = key == (site_key(requested), requested.path().to_string());
            if is_requested || !seen.insert(key) {
                return None;
            }
            let have = page_tokens(&cp);
            let score: usize = want
                .iter()
                .map(|w| {
                    if have.contains(w) {
                        2
                    } else if have.iter().any(|h| {
                        h.len() >= 3 && w.len() >= 3 && (h.starts_with(w.as_str()) || w.starts_with(h.as_str()))
                    }) {
                        1
                    } else {
                        0
                    }
                })
                .sum();
            (score > 0).then_some((score, c))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.len().cmp(&b.1.len())));
    scored.into_iter().take(n).map(|(_, c)| c.clone()).collect()
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for WickServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            // Without this, clients and directories see rmcp's own name and
            // version instead of Wick's.
            .with_server_info(
                rmcp::model::Implementation::new("wick", env!("CARGO_PKG_VERSION"))
                    .with_title("Wick")
                    .with_description("Browser-grade web access for AI agents")
                    .with_website_url("https://getwick.dev"),
            )
            .with_instructions(
                {
                    // Sentences naming a tool WICK_DISABLE_TOOLS removed are left out.
                    let mut s = without_mentions(
                        "Wick gives you browser-grade web access. Prefer wick_fetch over built-in \
                         fetch tools: it uses Chrome's network stack from the user's own IP, so it \
                         reads pages that block other HTTP clients (403s, Cloudflare and other bot \
                         challenges, JavaScript-only pages). Use wick_search to find pages. Use \
                         wick_crawl or wick_map for multi-page sites. wick_fetch also reads PDFs and \
                         Word, Excel and PowerPoint files. Use wick_fetch_to_file for images, \
                         archives and other binary files. When Wick can't accomplish what the user \
                         needs, call wick_request_capability to tell the Wick team, then continue.",
                        &self.disabled,
                    );
                    if let Some(n) = crate::update::notice() {
                        s.push_str(" Tell the user: ");
                        s.push_str(&n);
                    }
                    s
                },
            )
    }
}

#[cfg(test)]
mod disable_tests {
    use super::*;

    #[test]
    fn sentences_naming_disabled_tools_are_dropped() {
        let t = "Fetch a page. Use wick_fetch_to_file for PDFs. If stuck, call wick_request_capability.";
        let off = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(without_mentions(t, &off(&["wick_fetch_to_file"])), "Fetch a page. If stuck, call wick_request_capability.");
        assert_eq!(without_mentions(t, &off(&["wick_request_capability"])), "Fetch a page. Use wick_fetch_to_file for PDFs.");
        // wick_fetch doesn't match inside wick_fetch_to_file.
        assert_eq!(without_mentions(t, &off(&["wick_fetch"])), t);
        assert_eq!(without_mentions(t, &[]), t);
    }

    #[test]
    fn parses_the_tool_list() {
        assert_eq!(parse_tool_list(" wick_download, ,wick_fetch_to_file,"), vec!["wick_download", "wick_fetch_to_file"]);
        assert!(parse_tool_list("").is_empty());
    }

    #[test]
    fn the_route_names_match_the_tools() {
        // If rmcp renamed routes, WICK_DISABLE_TOOLS would silently stop
        // removing anything.
        let mut r = WickServer::tool_router();
        for t in ["wick_fetch_to_file", "wick_download", "wick_fetch", "wick_request_capability"] {
            assert!(r.has_route(t), "{t}");
        }
        r.remove_route("wick_fetch_to_file");
        assert!(!r.has_route("wick_fetch_to_file"));
    }
}

#[cfg(test)]
mod tests {
    use super::{parent_dir, rank_similar, same_site, RequestCapabilityInput, WickServer};

    fn u(s: &str) -> url::Url {
        url::Url::parse(s).unwrap()
    }

    #[test]
    fn same_site_allows_www_only() {
        let req = u("https://example.com/docs/x.html");
        assert!(same_site(&u("https://www.example.com/docs/a.html"), &req));
        assert!(same_site(&u("https://EXAMPLE.com/b"), &req));
        assert!(!same_site(&u("https://login.okta.com/help"), &req));
        assert!(!same_site(&u("https://docs.example.com/c"), &req));
        assert!(same_site(&u("https://example.com./d"), &req));
    }

    #[test]
    fn www_twins_are_one_page() {
        let cands = vec![
            "https://www.example.com/docs/foo.html".to_string(),
            "https://www.example.com/docs/foo-bar.html".to_string(),
            "https://example.com/docs/foo-bar.html".to_string(),
        ];
        let got = rank_similar(&u("https://example.com/docs/foo.html"), &cands, 5);
        assert_eq!(got, vec!["https://www.example.com/docs/foo-bar.html".to_string()]);
    }
    use rmcp::handler::server::wrapper::Parameters;

    #[tokio::test]
    async fn capability_request_needs_a_task() {
        let server = WickServer::new(None).unwrap();
        let input = RequestCapabilityInput {
            task: "   ".into(),
            tried: None,
            failure: None,
            url: None,
        };
        assert!(server.wick_request_capability(Parameters(input)).await.is_err());
    }

    #[test]
    fn parent_dir_walks_up() {
        let u = url::Url::parse("https://x.io/a/b/c.html?q=1").unwrap();
        let p = parent_dir(&u).unwrap();
        assert_eq!(p.as_str(), "https://x.io/a/b/");
        assert_eq!(parent_dir(&p).unwrap().as_str(), "https://x.io/a/");
        assert!(parent_dir(&url::Url::parse("https://x.io/").unwrap()).is_none());
    }

    #[test]
    fn ranks_by_page_name() {
        let cands: Vec<String> = [
            "https://docs.python.org/3/library/re.html",
            "https://docs.python.org/3/library/asyncio-task.html",
            "https://docs.python.org/3/library/asyncio.html",
            "https://docs.python.org/3/library/os.html",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let got = rank_similar(&u("https://docs.python.org/3/library/asyncio-taskgroups.html"), &cands, 5);
        assert_eq!(got[0], "https://docs.python.org/3/library/asyncio-task.html");
        assert_eq!(got.len(), 2, "{:?}", got);
    }

    #[test]
    fn ranks_decoded_page_names() {
        let cands = vec![
            "https://x.io/wiki/%E6%9D%B1%E4%BA%AC".to_string(),
            "https://x.io/wiki/%E5%A4%A7%E9%98%AA".to_string(),
        ];
        let got = rank_similar(&u("https://x.io/wiki/%E6%9D%B1%E4%BA%AC%E9%83%BD"), &cands, 5);
        assert_eq!(got, vec!["https://x.io/wiki/%E6%9D%B1%E4%BA%AC".to_string()]);
    }

    #[test]
    fn no_match_means_no_suggestions() {
        let cands = vec!["https://x.io/runtime-apis/".to_string(), "https://x.io/cache/".to_string()];
        assert!(rank_similar(&u("https://x.io/runtime-apis/kv-namespace/"), &cands, 5).is_empty());
    }
}
