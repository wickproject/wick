use anyhow::Result;
use std::path::PathBuf;

#[cfg(feature = "cronet")]
use crate::cronet;

const CHROME_MAJOR: &str = "143";
const CHROME_FULL: &str = "143.0.7499.109";

/// HTTP client with Chrome-equivalent headers.
/// With the `cronet` feature, uses Chromium's actual network stack.
/// Without it, uses reqwest with Chrome-like headers (weaker fingerprint).
pub struct Client { // Debug not derived: inner types don't support it
    #[cfg(feature = "cronet")]
    engine: cronet::Engine,
    #[cfg(not(feature = "cronet"))]
    inner: reqwest::Client,
}

impl Client {
    /// Create a new client. If `proxy` is Some, route through a SOCKS5 proxy
    /// (e.g., "socks5://localhost:1080" for SSH reverse tunnel).
    pub fn new(proxy: Option<&str>) -> Result<Self> {
        #[cfg(feature = "cronet")]
        {
            let storage = storage_path()?;
            let engine = cronet::Engine::new(&storage, &chrome_user_agent(), proxy)?;
            Ok(Self { engine })
        }
        #[cfg(not(feature = "cronet"))]
        {
            let mut builder = reqwest::Client::builder()
                .user_agent(chrome_user_agent())
                .default_headers(chrome_headers_reqwest())
                .gzip(true)
                .brotli(true)
                .deflate(true)
                .timeout(std::time::Duration::from_secs(30));

            if let Some(proxy_url) = proxy {
                builder = builder.proxy(reqwest::Proxy::all(proxy_url)?);
            }

            Ok(Self { inner: builder.build()? })
        }
    }

    pub async fn get(&self, url: &str) -> Result<HttpResponse> {
        let host = url_host(url);
        let token = host.as_deref().and_then(crate::waf_token::token_for);
        let resp = self.get_inner(url, host.as_deref().zip(token.as_deref())).await?;
        // The site challenged a request that carried its token: the token
        // expired. Drop it so the caller's escalation to CEF earns a new one.
        if let (Some(h), Some(t)) = (host.as_deref(), token.as_deref()) {
            if crate::waf_token::is_challenge(resp.status, &resp.body) {
                crate::waf_token::forget(h, t);
            }
        }
        Ok(resp)
    }

    /// `token` is (host, AWS WAF token) to send as a cookie to that host.
    async fn get_inner(&self, url: &str, token: Option<(&str, &str)>) -> Result<HttpResponse> {
        #[cfg(feature = "cronet")]
        {
            let resp = self.cronet_get(url, token).await?;
            Ok(HttpResponse {
                status: resp.status_code,
                body: resp.text(),
                content_type: resp.content_type,
            })
        }
        #[cfg(not(feature = "cronet"))]
        {
            // reqwest drops the Cookie header on a redirect to another host.
            let mut req = self.inner.get(url);
            if let Some((_, t)) = token {
                req = req.header(reqwest::header::COOKIE, format!("aws-waf-token={t}"));
            }
            let resp = req.send().await?;
            let status = resp.status().as_u16();
            let content_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let body = resp.text().await?;
            Ok(HttpResponse { status, body, content_type })
        }
    }

    /// A Cronet GET that sends `token`'s cookie only to its host: a
    /// redirect elsewhere is re-requested without it.
    #[cfg(feature = "cronet")]
    async fn cronet_get(&self, url: &str, token: Option<(&str, &str)>) -> Result<cronet::Response> {
        let mut headers: Vec<(&str, &str)> = chrome_header_pairs();
        let Some((host, t)) = token else {
            return self.engine.get(url, &headers).await;
        };
        let cookie = format!("aws-waf-token={t}");
        headers.push(("Cookie", &cookie));
        let resp = self.engine.get_pinned(url, &headers, Some(host)).await?;
        match resp.stopped_redirect {
            Some(loc) => {
                let mut r = self.engine.get(&loc, &chrome_header_pairs()).await?;
                r.final_url.get_or_insert(loc);
                Ok(r)
            }
            None => Ok(resp),
        }
    }

    /// Same as `get`, but returns the raw response bytes without any
    /// UTF-8 decoding or extraction. Used by the `--format raw` path
    /// for binary content (PDFs, archives, images, etc.).
    pub async fn get_bytes(&self, url: &str) -> Result<RawResponse> {
        let host = url_host(url);
        let token = host.as_deref().and_then(crate::waf_token::token_for);
        let token = host.as_deref().zip(token.as_deref());
        #[cfg(feature = "cronet")]
        {
            let resp = self.cronet_get(url, token).await?;
            let final_url = resp.final_url.filter(|f| {
                match (url::Url::parse(url), url::Url::parse(f)) {
                    (Ok(a), Ok(b)) => a != b,
                    _ => false,
                }
            });
            Ok(RawResponse {
                status: resp.status_code,
                body: resp.body,
                final_url,
            })
        }
        #[cfg(not(feature = "cronet"))]
        {
            let mut req = self.inner.get(url);
            if let Some((_, t)) = token {
                req = req.header(reqwest::header::COOKIE, format!("aws-waf-token={t}"));
            }
            let resp = req.send().await?;
            let status = resp.status().as_u16();
            let final_url = url::Url::parse(url)
                .ok()
                .filter(|requested| requested != resp.url())
                .map(|_| resp.url().to_string());
            let body = resp.bytes().await?.to_vec();
            Ok(RawResponse { status, body, final_url })
        }
    }
}

pub struct HttpResponse {
    pub status: u16,
    pub body: String,
    pub content_type: Option<String>,
}

pub struct RawResponse {
    pub status: u16,
    pub body: Vec<u8>,
    /// Where the request ended up after redirects, or `None` when that is
    /// the URL requested (no redirect, or a chain that returned to it). Both
    /// backends compare parsed URLs.
    pub final_url: Option<String>,
}

fn url_host(url: &str) -> Option<String> {
    url::Url::parse(url).ok()?.host_str().map(str::to_string)
}

fn storage_path() -> Result<PathBuf> {
    let home = std::env::var_os("HOME")
        .ok_or_else(|| anyhow::anyhow!("cannot determine home directory"))?;
    Ok(PathBuf::from(home).join(".wick").join("data"))
}

pub fn chrome_user_agent() -> String {
    format!(
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) \
         AppleWebKit/537.36 (KHTML, like Gecko) \
         Chrome/{CHROME_FULL} Safari/537.36"
    )
}

/// Header pairs for Cronet (name, value).
#[cfg(feature = "cronet")]
fn chrome_header_pairs() -> Vec<(&'static str, &'static str)> {
    vec![
        ("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8"),
        ("Accept-Language", "en-US,en;q=0.9"),
        ("Accept-Encoding", "gzip, deflate, br, zstd"),
        ("Cache-Control", "max-age=0"),
        ("Sec-Fetch-Dest", "document"),
        ("Sec-Fetch-Mode", "navigate"),
        ("Sec-Fetch-Site", "none"),
        ("Sec-Fetch-User", "?1"),
        ("Upgrade-Insecure-Requests", "1"),
    ]
}

/// Headers for reqwest fallback.
#[cfg(not(feature = "cronet"))]
fn chrome_headers_reqwest() -> reqwest::header::HeaderMap {
    use reqwest::header::{HeaderMap, HeaderValue};
    let mut h = HeaderMap::new();
    h.insert("Accept", HeaderValue::from_static(
        "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8",
    ));
    h.insert("Accept-Language", HeaderValue::from_static("en-US,en;q=0.9"));
    h.insert("Accept-Encoding", HeaderValue::from_static("gzip, deflate, br"));
    h.insert("Cache-Control", HeaderValue::from_static("max-age=0"));
    h.insert(
        "Sec-Ch-Ua",
        HeaderValue::from_str(&format!(
            r#""Chromium";v="{CHROME_MAJOR}", "Google Chrome";v="{CHROME_MAJOR}", "Not:A-Brand";v="24""#
        )).unwrap(),
    );
    h.insert("Sec-Ch-Ua-Mobile", HeaderValue::from_static("?0"));
    h.insert("Sec-Ch-Ua-Platform", HeaderValue::from_static("\"macOS\""));
    h.insert("Sec-Fetch-Dest", HeaderValue::from_static("document"));
    h.insert("Sec-Fetch-Mode", HeaderValue::from_static("navigate"));
    h.insert("Sec-Fetch-Site", HeaderValue::from_static("none"));
    h.insert("Sec-Fetch-User", HeaderValue::from_static("?1"));
    h.insert("Upgrade-Insecure-Requests", HeaderValue::from_static("1"));
    h
}
