# Wick

[![wickproject/wick MCP server](https://glama.ai/mcp/servers/wickproject/wick/badges/score.svg)](https://glama.ai/mcp/servers/wickproject/wick)

**Browser-grade web access for AI agents.** [Docs](https://getwick.dev/docs.html) | [Blog](https://getwick.dev/blog/) | [getwick.dev](https://getwick.dev)

Your AI agent gets blocked on the web. Wick fixes that.

Wick is an MCP server that uses Chrome's actual network stack so the TLS fingerprint is identical to a real browser. It runs locally from your own IP and returns clean markdown. When a page is blocked or needs JavaScript, it can fall back to a real Chromium renderer. It's free and MIT licensed.

On a test of 25 popular sites behind Cloudflare, Akamai, PerimeterX, DataDome and AWS WAF, it returned the real page for 24 ([results](#how-well-it-works)).

Built by the creator of [Lantern](https://lantern.io), a censorship circumvention tool used by 150M+ people in Iran, China, and Russia. The same TLS evasion techniques that bypass government censors, applied to anti-bot walls.

```
Agent: I'll fetch that page for you.
       [uses wick_fetch]

Result: 200 OK

# The New York Times - Breaking News
Led by the freshman forward Cameron Boozer,
the No. 1 overall seed faces a tough test...
```

## Install

**macOS (Homebrew):**
```bash
brew tap wickproject/wick && brew trust --formula wickproject/wick/wick && brew install wick
wick setup
```

**Linux x64 or arm64 (glibc 2.31+: Debian 11, Ubuntu 20.04 or newer), without Node:**
```bash
mkdir -p ~/.local/lib/wick ~/.local/bin
curl -fsSL https://github.com/wickproject/wick/releases/latest/download/wick-linux-$(uname -m | sed "s/x86_64/amd64/;s/aarch64/arm64/").tar.gz | tar xz -C ~/.local/lib/wick
ln -sf ~/.local/lib/wick/wick ~/.local/bin/wick
~/.local/bin/wick setup   # add ~/.local/bin to your PATH if it is not already
```

**npm (macOS arm64, Linux x64/arm64 with glibc 2.31+):**
```bash
npm install -g wick-mcp
wick setup
```

`wick setup` auto-detects your MCP clients (Claude Code, Cursor, etc.) and configures them.

**Chromium renderer (optional, recommended):**
```bash
wick install cef
```
Pages that are blocked or render only with JavaScript need it. It's available for macOS arm64 and Linux x64, and needs no root. On Linux it lists any system libraries it's missing, with the command that installs them. Without it, Wick uses Chrome's network stack alone, and a page that needs the renderer comes back with a hint to install it.

**Rendering with your own Chrome (experimental, opt-in):** `WICK_RENDERER=chrome` renders with your installed Google Chrome (or Chromium) instead, with nothing to download. Wick runs it headless with its own profile, `~/.wick/chrome-profile`, never yours, so it doesn't see your sign-ins, and talks to it over a private pipe, not a debugging port other programs could reach. `WICK_CHROME_PATH` points Wick at a Chrome it doesn't find on its own. It's off by default because it gets through fewer bot defenses than the renderer: in our tests, DataDome, PerimeterX, AWS WAF and Cloudflare began challenging it from our IP after a few dozen renders while the renderer kept passing, and since your own Chrome shares its fingerprint, they may challenge your browsing too.

When the renderer gets through an AWS WAF challenge (IMDb, Amazon and others), Wick keeps the site's challenge token in `~/.wick/aws-waf-tokens.json` and sends it on later requests, so those come back in about a second instead of a full render. Pages that build their content with JavaScript can return less this way. IMDb's Top 250 lists 25 titles, so pass `render='cef'` for the whole page. After upgrading Wick, run `wick install cef` again when `wick status` says the renderer has an update.

## Tools

### `wick_fetch`

Fetch any URL and get clean, LLM-friendly markdown. Sites that block standard HTTP clients return full content because Wick uses Chrome's actual TLS fingerprint.

PDFs and Word, Excel and PowerPoint files (`.docx`, `.xlsx`, `.pptx`, and the older `.doc`, `.xls`, `.ppt`) come back as markdown too: headings, lists and tables, a table per spreadsheet sheet, and a section per slide. `format: "text"` gives plain text. Wick converts documents of up to 100 MB; scanned PDFs (images of text) have no text to return.

```
wick fetch https://www.nytimes.com
```

| Parameter | Type | Default | Description |
|---|---|---|---|
| `url` | string | required | The URL to fetch |
| `format` | string | `"markdown"` | Output: `markdown`, `html`, or `text` |
| `render` | string | `"auto"` | `auto` uses Chrome's network stack and switches to the Chromium renderer for a blocked or JavaScript-only page, or a site known to need it. `cef` forces the renderer, `cronet` never uses it |
| `wait_for_selector` | string | none | CSS selector to wait for before capturing a rendered page |
| `main_content` | bool | `true` | Only the page's main content (the article, docs or post), without navigation, sidebars, footers and banners. Listings and home pages come back whole. `false` for the whole page (CLI: `--full-page`) |
| `respect_robots` | bool | `true` | Whether to respect robots.txt |

A 404 lists likely URLs on the same site.

### `wick_fetch_to_file`

Save the raw response (images, archives, or a PDF to keep as a file) to a local file. Creates missing parent directories, and overwrites an existing file. Not in the Docker image (see below).

```
wick fetch --format raw https://example.com/paper.pdf > paper.pdf
```

### `wick_crawl`

Crawl a website starting from a URL. Follows same-domain links, fetches each page through Chrome's TLS pipeline, and returns markdown for every page.

```
wick crawl https://docs.example.com --depth 2 --max-pages 10
```

| Parameter | Type | Default | Description |
|---|---|---|---|
| `url` | string | required | Starting URL |
| `max_depth` | number | `2` | How many links deep to follow (max 5) |
| `max_pages` | number | `10` | Pages to fetch (max 50) |
| `path_filter` | string | none | Only crawl paths starting with this prefix |
| `format` | string | `"markdown"` | Output: `markdown`, `html`, or `text` |
| `main_content` | bool | `true` | Only each page's main content (CLI: `--full-page` for whole pages) |
| `respect_robots` | bool | `true` | Whether to respect robots.txt |

### `wick_map`

Discover all URLs on a site. Checks sitemap.xml first, then follows links.

```
wick map https://example.com --limit 100
```

| Parameter | Type | Default | Description |
|---|---|---|---|
| `url` | string | required | Starting URL |
| `limit` | number | `100` | Max URLs to discover (max 5000) |
| `use_sitemap` | bool | `true` | Check sitemap.xml first |
| `path_filter` | string | none | Only include paths with this prefix |
| `respect_robots` | bool | `true` | Whether to respect robots.txt |

### `wick_search`

Search the web (DuckDuckGo). Returns 5 results by default (`num_results`, up to 20). Use `wick_fetch` to read any result in full.

```
wick search "rust async runtime"
```

### `wick_download`

Download video and audio from Reddit, YouTube, Twitter, and 1000+ other sites. Powered by yt-dlp. Not in the Docker image (see below).

```
wick download "https://v.redd.it/4uofpbxa97rg1" -o ./archive
```

### `wick_session`

Clear cookies and session data to start fresh (`action: "clear"`).

### `wick_request_capability`

Lets an agent tell the Wick team about something it needed and Wick couldn't do. Before sending, URLs are reduced to their hostname, and emails, long numbers and key-like strings are removed (best effort). Requests are kept for 30 days.

## Docker

```bash
docker build -t wick .
docker run -i --rm wick            # MCP over stdin/stdout
```

The image installs the release named in the `Dockerfile` (`--build-arg WICK_VERSION=latest` for the newest) and fetches with Chrome's network stack only, without the Chromium renderer. A container is thrown away after use, so `WICK_DISABLE_TOOLS=wick_fetch_to_file,wick_download` leaves out the tools that write files for you (and `wick_download` needs yt-dlp, which the image doesn't have). With a volume mounted, `-e WICK_DISABLE_TOOLS=wick_download` keeps `wick_fetch_to_file`. `WICK_DISABLE_TOOLS` takes any comma-separated MCP tool names; in the HTTP API it only affects `/v1/fetch/file` (removed with `wick_fetch_to_file`). Telemetry is on unless `-e WICK_TELEMETRY=0`.

## HTTP API

Wick also runs as a local HTTP API server, making it accessible to any tool — Python, LangChain, n8n, curl, custom agents.

```bash
wick serve --api
# Wick <version> API server running at http://127.0.0.1:8090
```

```bash
# Fetch a page
curl "http://localhost:8090/v1/fetch?url=https://nytimes.com"

# Crawl a site
curl "http://localhost:8090/v1/crawl?url=https://docs.example.com&max_pages=5"

# Discover URLs
curl "http://localhost:8090/v1/map?url=https://example.com"

# Search
curl "http://localhost:8090/v1/search?q=rust+async"
```

```python
import requests
r = requests.get("http://localhost:8090/v1/fetch", params={"url": "https://nytimes.com"})
print(r.json()["content"])  # clean markdown
```

All endpoints return JSON. [Full API docs](https://getwick.dev/docs.html#api-server).

## How well it works

**Real use, last 30 days** (Wick's anonymous telemetry, to November 29, 2026): of 8,577 fetches across 2,479 sites, 89.6% got a successful response. That overstates a little: until 0.13.7, a challenge page served with a success status counted as a success, and at least 1.2% of fetches were AWS WAF challenges (HTTP 202). About 3% were blocked outright (403, 429, 503 or a CAPTCHA). Most of the rest were 404s and network errors. [Live per-site stats](https://getwick.dev/stats.html).

**25 bot-protected sites** (November 29, 2026; Wick 0.13.8 on macOS from a home connection). A site passes when Wick returns HTTP 200 with the real page, not a challenge, a block or a sign-in wall.

| Protection | Sites | With renderer | Network stack only |
|---|---|---|---|
| Minimal | Wikipedia, GitHub, Hacker News, ArXiv, NPR | 5/5 | 5/5 |
| Cloudflare | Stack Overflow, Medium, ESPN, Craigslist, IMDb | 5/5 | 3/5 |
| Aggressive | NYTimes, Reddit, Amazon, LinkedIn, Indeed, Zillow, Yelp | 7/7 | 4/7 |
| PerimeterX / Akamai | Glassdoor, Walmart, Target, Best Buy, Pinterest, Instagram, X | 6/7 | 4/7 |
| Very aggressive | Bloomberg | 1/1 | 1/1 |
| **Total** | | **24/25** | **17/25** |

The one miss with the renderer is Instagram's home page, which shows a sign-in page to anyone who isn't logged in; profile pages, such as `instagram.com/natgeo/`, return content. "Network stack only" is `render=cronet`, which is what you get without `wick install cef`. Results vary with your IP and over time, as sites change their defenses: between two runs that day, Indeed and Pinterest each passed once and failed once without the renderer.

Hosted scraping services (Firecrawl, Bright Data, Browserbase) fetch from their own servers and bill per page or per hour. Wick runs on your machine, from your IP, and is free.

## Why agents get blocked

Anti-bot systems fingerprint the TLS handshake — the cipher suites, extensions, and ordering that your HTTP client uses. Go, Python, and Node libraries have distinct TLS signatures that Cloudflare and Akamai identify in milliseconds.

Wick uses Chrome's actual network stack (Cronet — the same BoringSSL and HTTP/2 implementation in real Chrome), so the fingerprint is indistinguishable from a real browser. No simulation, no header spoofing — the real thing.

## Configure agents to always use Wick

**Claude Code** — add to `CLAUDE.md`:
```
When fetching web pages, always use wick_fetch instead of the built-in WebFetch tool.
Use wick_search for web searches. Use wick_crawl to read multi-page sites.
```

**Cursor** — add to `.cursorrules`:
```
Use wick_fetch to read any URL. Use wick_search for web searches.
Use wick_crawl to read documentation sites and multi-page content.
```

**Other MCP agents** — add to your system prompt or `AGENTS.md`:
```
Use wick_fetch, wick_search, wick_crawl, and wick_map MCP tools for all web access.
Always prefer these over built-in fetch/browse capabilities.
```

## Building from source

```bash
cd rust
cargo build --release
```

The binary is at `rust/target/release/wick`.

## License

MIT

---

[getwick.dev](https://getwick.dev) | [Docs](https://getwick.dev/docs.html) | [Blog](https://getwick.dev/blog/) | [hello@getwick.dev](mailto:hello@getwick.dev)
