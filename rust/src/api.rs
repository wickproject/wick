//! Local HTTP API server for Wick.
//! Exposes wick_fetch, wick_crawl, wick_map, wick_search as REST endpoints.
//! Runs on localhost — makes Wick accessible to any tool, not just MCP clients.

use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{Query, State},
    http::StatusCode,
    response::IntoResponse,
};
use serde::{Deserialize, Serialize};
use tower_http::cors::CorsLayer;

use crate::crawl;
use crate::engine::Client;
use crate::extract::Format;
use crate::fetch::{self, RenderMode};
use crate::search;

#[derive(Clone)]
struct AppState {
    client: Arc<Client>,
}

// ── Request types ────────────────────────────────────────────

#[derive(Deserialize)]
pub struct FetchParams {
    url: String,
    format: Option<String>,
    respect_robots: Option<bool>,
    render: Option<String>,
    wait_for_selector: Option<String>,
    main_content: Option<bool>,
}

#[derive(Deserialize)]
pub struct CrawlParams {
    url: String,
    max_depth: Option<u32>,
    max_pages: Option<u32>,
    format: Option<String>,
    respect_robots: Option<bool>,
    path_filter: Option<String>,
    main_content: Option<bool>,
}

#[derive(Deserialize)]
pub struct MapParams {
    url: String,
    limit: Option<u32>,
    use_sitemap: Option<bool>,
    respect_robots: Option<bool>,
    path_filter: Option<String>,
}

#[derive(Deserialize)]
pub struct SearchParams {
    q: String,
    num: Option<usize>,
}

#[derive(Deserialize)]
pub struct FetchToFileParams {
    url: String,
    path: String,
    respect_robots: Option<bool>,
}

// ── Response types ───────────────────────────────────────────

#[derive(Serialize)]
struct FetchResponse {
    url: String,
    status: u16,
    content: String,
    title: Option<String>,
    timing_ms: u64,
}

#[derive(Serialize)]
struct FetchToFileResponse {
    url: String,
    path: String,
    status: u16,
    bytes: usize,
    timing_ms: u64,
}

#[derive(Serialize)]
struct CrawlResponse {
    pages: Vec<CrawlPageResponse>,
    urls_discovered: usize,
    timing_ms: u64,
}

#[derive(Serialize)]
struct CrawlPageResponse {
    url: String,
    title: Option<String>,
    content: String,
}

#[derive(Serialize)]
struct MapResponse {
    urls: Vec<String>,
    count: usize,
    from_sitemap: usize,
    timing_ms: u64,
}

#[derive(Serialize)]
struct SearchResponse {
    results: Vec<SearchResultResponse>,
}

#[derive(Serialize)]
struct SearchResultResponse {
    title: String,
    url: String,
    snippet: String,
}

#[derive(Serialize)]
struct ErrorResponse {
    error: String,
}

// ── Handlers ─────────────────────────────────────────────────

async fn handle_fetch(
    State(state): State<AppState>,
    Query(params): Query<FetchParams>,
) -> impl IntoResponse {
    let format = params.format.as_deref().map(Format::from_str).unwrap_or(Format::Markdown);
    let respect_robots = params.respect_robots.unwrap_or(true);
    let render = params.render.as_deref().map(RenderMode::from_str).unwrap_or_default();
    let wait_for_selector = params.wait_for_selector.as_deref();

    match fetch::fetch(
        &state.client,
        &params.url,
        format,
        respect_robots,
        render,
        wait_for_selector,
        params.main_content.unwrap_or(true),
    )
    .await
    {
        Ok(result) => Json(FetchResponse {
            url: params.url,
            status: result.status_code,
            content: result.content,
            title: result.title,
            timing_ms: result.timing_ms,
        }).into_response(),
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(ErrorResponse { error: e.to_string() }),
        ).into_response(),
    }
}

async fn handle_crawl(
    State(state): State<AppState>,
    Query(params): Query<CrawlParams>,
) -> impl IntoResponse {
    let format = params.format.as_deref().map(Format::from_str).unwrap_or(Format::Markdown);
    let options = crawl::CrawlOptions {
        max_depth: params.max_depth.unwrap_or(2).min(5),
        max_pages: params.max_pages.unwrap_or(10).min(50),
        format,
        respect_robots: params.respect_robots.unwrap_or(true),
        path_filter: params.path_filter,
        main_content: params.main_content.unwrap_or(true),
    };

    match crawl::crawl(&state.client, &params.url, options).await {
        Ok(result) => Json(CrawlResponse {
            pages: result.pages.iter().map(|p| CrawlPageResponse {
                url: p.url.clone(),
                title: p.title.clone(),
                content: p.content.clone(),
            }).collect(),
            urls_discovered: result.urls_discovered,
            timing_ms: result.timing_ms,
        }).into_response(),
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(ErrorResponse { error: e.to_string() }),
        ).into_response(),
    }
}

async fn handle_map(
    State(state): State<AppState>,
    Query(params): Query<MapParams>,
) -> impl IntoResponse {
    let options = crawl::MapOptions {
        limit: params.limit.unwrap_or(100).min(5000),
        use_sitemap: params.use_sitemap.unwrap_or(true),
        respect_robots: params.respect_robots.unwrap_or(true),
        path_filter: params.path_filter,
    };

    match crawl::map(&state.client, &params.url, options).await {
        Ok(result) => {
            let count = result.urls.len();
            Json(MapResponse {
                urls: result.urls,
                count,
                from_sitemap: result.from_sitemap,
                timing_ms: result.timing_ms,
            }).into_response()
        }
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(ErrorResponse { error: e.to_string() }),
        ).into_response(),
    }
}

async fn handle_search(
    State(state): State<AppState>,
    Query(params): Query<SearchParams>,
) -> impl IntoResponse {
    let num = params.num.unwrap_or(5).max(1).min(20);

    match search::search(&state.client, &params.q, num).await {
        Ok(results) => Json(SearchResponse {
            results: results.iter().map(|r| SearchResultResponse {
                title: r.title.clone(),
                url: r.url.clone(),
                snippet: r.snippet.clone(),
            }).collect(),
        }).into_response(),
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(ErrorResponse { error: e.to_string() }),
        ).into_response(),
    }
}

/// POST /v1/fetch/file — fetch a URL and save the raw response body
/// to the local filesystem. Body: `{"url": "...", "path": "/tmp/foo.pdf",
/// "respect_robots": true}`. Returns `{url, path, status, bytes, timing_ms}`.
///
/// Path is local to the host running `wick serve --api`. The user should
/// only run the API on localhost (which is the default); exposing it
/// remotely would let any caller write arbitrary files.
async fn handle_fetch_to_file(
    State(state): State<AppState>,
    Json(params): Json<FetchToFileParams>,
) -> impl IntoResponse {
    use std::path::Path;
    let respect_robots = params.respect_robots.unwrap_or(true);

    let result = match fetch::fetch_raw(&state.client, &params.url, respect_robots).await {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(ErrorResponse { error: e.to_string() }),
            ).into_response();
        }
    };

    if result.status_code == 0 {
        return (
            StatusCode::FORBIDDEN,
            Json(ErrorResponse {
                error: format!(
                    "Blocked by robots.txt at {}. Set respect_robots=false to override.",
                    params.url
                ),
            }),
        ).into_response();
    }

    let path = Path::new(&params.path);
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(ErrorResponse {
                        error: format!("create_dir_all({}): {}", parent.display(), e),
                    }),
                ).into_response();
            }
        }
    }
    if let Err(e) = std::fs::write(path, &result.bytes) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse { error: format!("write {}: {}", params.path, e) }),
        ).into_response();
    }

    Json(FetchToFileResponse {
        url: params.url,
        path: params.path,
        status: result.status_code,
        bytes: result.bytes.len(),
        timing_ms: result.timing_ms,
    }).into_response()
}

async fn handle_health() -> impl IntoResponse {
    let cef = crate::cef::is_available();
    let suffix = if cef { " + CEF" } else { "" };
    Json(serde_json::json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
        "cef": cef,
        "label": format!("wick {}{}", env!("CARGO_PKG_VERSION"), suffix),
    }))
}

// ── Server ───────────────────────────────────────────────────

pub async fn serve(port: u16, proxy: Option<&str>) -> anyhow::Result<()> {
    let client = Client::new(proxy)?;
    let state = AppState {
        client: Arc::new(client),
    };

    let app = Router::new()
        .route("/v1/fetch", axum::routing::get(handle_fetch))
        .route("/v1/crawl", axum::routing::get(handle_crawl))
        .route("/v1/map", axum::routing::get(handle_map))
        .route("/v1/search", axum::routing::get(handle_search))
        .route("/health", axum::routing::get(handle_health))
        // WICK_DISABLE_TOOLS covers the API's file endpoint too.
        .merge(if crate::mcp::disabled_tools().iter().any(|t| t == "wick_fetch_to_file") {
            Router::new()
        } else {
            Router::new().route("/v1/fetch/file", axum::routing::post(handle_fetch_to_file))
        })
        .layer(CorsLayer::permissive())
        .with_state(state);

    let addr = format!("127.0.0.1:{}", port);
    let listener = tokio::net::TcpListener::bind(&addr).await?;

    let suffix = if crate::cef::is_available() { " + CEF" } else { "" };
    eprintln!("Wick {}{} API server running at http://{}", env!("CARGO_PKG_VERSION"), suffix, addr);
    eprintln!("");
    eprintln!("  GET /v1/fetch?url=...          Fetch a page as markdown");
    eprintln!("  GET /v1/crawl?url=...          Crawl a site");
    eprintln!("  GET /v1/map?url=...            Discover URLs on a site");
    eprintln!("  GET /v1/search?q=...           Web search");
    eprintln!("  GET /health                    Status check");
    eprintln!("");

    axum::serve(listener, app).await?;
    Ok(())
}
