use anyhow::Result;
use std::path::PathBuf;

#[cfg(feature = "cronet")]
use crate::cronet;

// Must match the Chromium that libcronet is built from (scripts/download-*),
// so the TLS fingerprint and the claimed browser agree.
const CHROME_MAJOR: usize = 154;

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
        #[cfg(feature = "cronet")]
        {
            let (resp, sent) = self.cronet_get(url).await?;
            let resp = HttpResponse::new(
                url,
                resp.status_code,
                resp.body,
                resp.content_type,
                resp.final_url,
            );
            drop_if_challenged(sent, resp.status, resp.body.as_bytes());
            Ok(resp)
        }
        // Without Cronet (reqwest follows redirects itself), AWS WAF tokens
        // aren't sent: picking one per redirect hop needs `cronet_get`.
        #[cfg(not(feature = "cronet"))]
        {
            let resp = self.inner.get(url).send().await?;
            let status = resp.status().as_u16();
            let content_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let final_url = (resp.url().as_str() != url).then(|| resp.url().to_string());
            if crate::document::may_be_document(content_type.as_deref()) {
                let bytes = resp.bytes().await?.to_vec();
                return Ok(HttpResponse::new(url, status, bytes, content_type, final_url));
            }
            let body = resp.text().await?;
            Ok(HttpResponse { status, body, content_type, final_url, document: None })
        }
    }

    /// A Cronet GET that sends each origin's AWS WAF token only to that
    /// origin. Redirects within an origin are followed by Cronet; one to
    /// another scheme or host stops, and is re-requested here with the new
    /// origin's token, if it has one. Returns the response and the
    /// (host, token) the final request carried.
    #[cfg(feature = "cronet")]
    async fn cronet_get(&self, url: &str) -> Result<(cronet::Response, Option<(String, String)>)> {
        let mut url = url.to_string();
        let mut redirected = false;
        // Chrome allows 20 redirects. This counts only the cross-origin
        // ones wick follows; Cronet follows same-origin ones itself.
        for _ in 0..=20 {
            let host = url_host(&url);
            let sent = https_token(&url);
            let https = url::Url::parse(&url).is_ok_and(|u| u.scheme() == "https");
            let mut headers: Vec<(&str, &str)> = chrome_header_pairs_for(https);
            let cookie = cookie_for_hop(&url, sent.as_ref().map(|(_, t)| t.as_str()));
            if let Some(c) = cookie.as_deref() {
                headers.push(("Cookie", c));
            }
            // With CAPTCHA cookies for this host, which are path-scoped,
            // stop at every redirect so each hop gets its own selection.
            let path_scoped = host.as_deref().is_some_and(crate::captcha::has_cookies);
            let mut resp = self.engine.get_pinned(&url, &headers, host.as_deref(), path_scoped).await?;
            match resp.stopped_redirect.take() {
                Some(loc) => {
                    redirected = true;
                    url = loc;
                }
                None => {
                    if redirected && resp.final_url.is_none() {
                        resp.final_url = Some(url);
                    }
                    return Ok((resp, sent));
                }
            }
        }
        anyhow::bail!("too many redirects [ERR_TOO_MANY_REDIRECTS]")
    }

    /// Same as `get`, but returns the raw response bytes without any
    /// UTF-8 decoding or extraction. Used by the `--format raw` path
    /// for binary content (PDFs, archives, images, etc.).
    pub async fn get_bytes(&self, url: &str) -> Result<RawResponse> {
        #[cfg(feature = "cronet")]
        {
            let (resp, sent) = self.cronet_get(url).await?;
            drop_if_challenged(sent, resp.status_code, &resp.body);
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
            let resp = self.inner.get(url).send().await?;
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
    /// Where the request ended up after redirects, if it was redirected.
    pub final_url: Option<String>,
    /// A PDF or Office document in a successful response, with its raw
    /// bytes, which UTF-8 decoding would corrupt. `body` is empty then.
    pub document: Option<(crate::document::Kind, Vec<u8>)>,
}

impl HttpResponse {
    /// From a raw body: a document (see `document::detect`) keeps its
    /// bytes; anything else is decoded as UTF-8.
    fn new(
        requested: &str,
        status: u16,
        bytes: Vec<u8>,
        content_type: Option<String>,
        final_url: Option<String>,
    ) -> Self {
        let kind = if (200..300).contains(&status)
            && crate::document::may_be_document(content_type.as_deref())
        {
            let urls: Vec<url::Url> = [final_url.as_deref(), Some(requested)]
                .into_iter()
                .flatten()
                .filter_map(|u| url::Url::parse(u).ok())
                .collect();
            let refs: Vec<&url::Url> = urls.iter().collect();
            crate::document::detect(content_type.as_deref(), &refs, &bytes)
        } else {
            None
        };
        match kind {
            Some(k) => Self { status, body: String::new(), content_type, final_url, document: Some((k, bytes)) },
            None => {
                let body = match String::from_utf8(bytes) {
                    Ok(s) => s,
                    Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
                };
                Self { status, body, content_type, final_url, document: None }
            }
        }
    }
}

pub struct RawResponse {
    pub status: u16,
    pub body: Vec<u8>,
    /// Where the request ended up after redirects, or `None` when that is
    /// the URL requested (no redirect, or a chain that returned to it). Both
    /// backends compare parsed URLs.
    pub final_url: Option<String>,
}

/// The (host, AWS WAF token) to send with a request for `url`: only over
/// https, as a browser would send the Secure cookie.
#[cfg(feature = "cronet")]
fn https_token(url: &str) -> Option<(String, String)> {
    let u = url::Url::parse(url).ok()?;
    if u.scheme() != "https" {
        return None;
    }
    let host = u.host_str()?.to_string();
    let token = crate::waf_token::token_for(&host)?;
    Some((host, token))
}

/// The Cookie header for one request: the host's AWS WAF token and any
/// cookies a CAPTCHA solve earned for it, sent only over https (they are
/// Secure cookies in a browser).
#[cfg(feature = "cronet")]
fn cookie_for_hop(url: &str, waf_token: Option<&str>) -> Option<String> {
    let u = url::Url::parse(url).ok()?;
    if u.scheme() != "https" {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    if let Some(t) = waf_token {
        parts.push(format!("aws-waf-token={t}"));
    }
    if let Some(c) = u.host_str().and_then(|h| crate::captcha::cookie_header(h, u.path())) {
        parts.push(c);
    }
    (!parts.is_empty()).then(|| parts.join("; "))
}

/// The site challenged a request that carried its token: the token
/// expired. Drop it (off the async worker: it takes a file lock) so the
/// caller's escalation to CEF earns a new one.
#[cfg(feature = "cronet")]
fn drop_if_challenged(sent: Option<(String, String)>, status: u16, body: &[u8]) {
    let Some((host, token)) = sent else { return };
    if crate::waf_token::is_challenge(status, body) {
        let forget = move || crate::waf_token::forget(&host, &token);
        match tokio::runtime::Handle::try_current() {
            Ok(h) => {
                h.spawn_blocking(forget);
            }
            Err(_) => forget(),
        }
    }
}

#[cfg_attr(not(feature = "cronet"), allow(dead_code))]
fn url_host(url: &str) -> Option<String> {
    url::Url::parse(url).ok()?.host_str().map(str::to_string)
}

fn storage_path() -> Result<PathBuf> {
    let home = std::env::var_os("HOME")
        .ok_or_else(|| anyhow::anyhow!("cannot determine home directory"))?;
    Ok(PathBuf::from(home).join(".wick").join("data"))
}

/// Chrome's reduced user agent: since UA reduction, Chrome sends only its
/// major version (`Chrome/143.0.0.0`). A full build number marks a client
/// that isn't Chrome.
pub fn chrome_user_agent() -> String {
    format!(
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) \
         AppleWebKit/537.36 (KHTML, like Gecko) \
         Chrome/{CHROME_MAJOR}.0.0.0 Safari/537.36"
    )
}

/// Header pairs for Cronet (name, value): what Chrome sends for a
/// top-level navigation typed into the address bar, in Chrome's order and
/// with Chrome's HTTP/1.1 casing (HTTP/2 and 3 lowercase every name). The
/// user agent is passed here, not left to Cronet, which would append it last
/// (a tell: Chrome sends it right after the client hints). Client hints and
/// Sec-Fetch-* go only to https, as in Chrome (secure contexts only).
#[cfg(feature = "cronet")]
fn chrome_header_pairs_for(https: bool) -> Vec<(&'static str, &'static str)> {
    let mut h = Vec::with_capacity(12);
    if https {
        h.push(("sec-ch-ua", sec_ch_ua()));
        h.push(("sec-ch-ua-mobile", "?0"));
        h.push(("sec-ch-ua-platform", "\"macOS\""));
    }
    h.push(("Upgrade-Insecure-Requests", "1"));
    h.push(("User-Agent", user_agent()));
    // Chrome also offers application/signed-exchange, which Wick can't
    // decode, so it's left out.
    h.push(("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8"));
    if https {
        h.push(("Sec-Fetch-Site", "none"));
        h.push(("Sec-Fetch-Mode", "navigate"));
        h.push(("Sec-Fetch-User", "?1"));
        h.push(("Sec-Fetch-Dest", "document"));
    }
    h.push(("Accept-Encoding", "gzip, deflate, br, zstd"));
    h.push(("Accept-Language", "en-US,en;q=0.9"));
    h
}

#[cfg(feature = "cronet")]
fn user_agent() -> &'static str {
    static UA: std::sync::LazyLock<String> = std::sync::LazyLock::new(chrome_user_agent);
    &UA
}

#[cfg(feature = "cronet")]
fn sec_ch_ua() -> &'static str {
    static V: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| brand_list(CHROME_MAJOR));
    &V
}

/// Chrome's brands for a major version, in order, built the way Chromium
/// does (user_agent_utils.cc): a GREASE brand whose punctuation, version
/// and position all derive from the major version. Each is (brand, version).
pub(crate) fn brand_entries(major: usize) -> Vec<(String, String)> {
    const CHARS: [&str; 11] = [" ", "(", ":", "-", ".", "/", ")", ";", "=", "?", "_"];
    const VERSIONS: [&str; 3] = ["8", "99", "24"];
    const ORDERS: [[usize; 3]; 6] = [[0, 1, 2], [0, 2, 1], [1, 0, 2], [1, 2, 0], [2, 0, 1], [2, 1, 0]];
    let grease = (
        format!("Not{}A{}Brand", CHARS[major % CHARS.len()], CHARS[(major + 1) % CHARS.len()]),
        VERSIONS[major % VERSIONS.len()].to_string(),
    );
    let chromium = ("Chromium".to_string(), major.to_string());
    let chrome = ("Google Chrome".to_string(), major.to_string());
    let order = ORDERS[major % ORDERS.len()];
    let mut slots = [grease.clone(), grease.clone(), grease.clone()];
    slots[order[0]] = grease;
    slots[order[1]] = chromium;
    slots[order[2]] = chrome;
    slots.to_vec()
}

/// Chrome's `sec-ch-ua` value for a major version (see [`brand_entries`]).
fn brand_list(major: usize) -> String {
    brand_entries(major)
        .into_iter()
        .map(|(b, v)| format!("\"{b}\";v=\"{v}\""))
        .collect::<Vec<_>>()
        .join(", ")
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
        HeaderValue::from_str(&brand_list(CHROME_MAJOR)).unwrap(),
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

#[cfg(all(test, feature = "cronet"))]
mod tests {
    /// Network test: run with `cargo test --features cronet -- --ignored`.
    #[tokio::test]
    #[ignore]
    async fn captcha_cookies_reach_the_site_over_https_only() {
        crate::captcha::store_cookie("httpbin.org", "/", "datadome", "netcheck42");
        let client = super::Client::new(None).unwrap();
        let https = client.get("https://httpbin.org/headers").await.unwrap();
        assert!(https.body.contains("datadome=netcheck42"), "{}", https.body);
        let http = client.get("http://httpbin.org/headers").await.unwrap();
        assert!(!http.body.contains("netcheck42"), "{}", http.body);
        // A path-scoped cookie is chosen per hop: /redirect-to has no match,
        // the /headers it redirects to does.
        crate::captcha::store_cookie("httpbin.org", "/headers", "scoped", "pathcheck7");
        let r = client.get("https://httpbin.org/redirect-to?url=%2Fheaders").await.unwrap();
        assert!(r.body.contains("scoped=pathcheck7"), "{}", r.body);
    }
}

#[cfg(test)]
mod brand_tests {
    #[test]
    fn user_agent_is_reduced_and_matches_the_brand_list() {
        let ua = super::chrome_user_agent();
        assert!(ua.contains(&format!("Chrome/{}.0.0.0 ", super::CHROME_MAJOR)), "{ua}");
        assert!(!ua.contains("HeadlessChrome") && !ua.contains("Electron"));
        assert!(super::brand_list(super::CHROME_MAJOR).contains(&format!("\"Chromium\";v=\"{}\"", super::CHROME_MAJOR)));
    }

    #[cfg(feature = "cronet")]
    #[test]
    fn client_hints_and_sec_fetch_only_over_https() {
        let names = |https| super::chrome_header_pairs_for(https).iter().map(|(n, _)| n.to_ascii_lowercase()).collect::<Vec<_>>();
        let plain = names(false);
        assert!(!plain.iter().any(|n| n.starts_with("sec-")), "{plain:?}");
        let secure = names(true);
        assert_eq!(secure.first().map(String::as_str), Some("sec-ch-ua"));
        assert!(secure.iter().any(|n| n == "sec-fetch-mode"));
    }

    #[test]
    fn matches_real_chrome_158() {
        // Captured from Chrome 158's request to tls.peet.ws.
        assert_eq!(
            super::brand_list(158),
            "\"Chromium\";v=\"158\", \"Not.A/Brand\";v=\"24\", \"Google Chrome\";v=\"158\""
        );
    }
}
