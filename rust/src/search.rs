use anyhow::Result;
use scraper::{Html, Selector};

use crate::engine::Client;

/// A single search result.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SearchResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

/// Search the web via DuckDuckGo's HTML interface.
/// Returns up to `num_results` results (default 5).
pub async fn search(client: &Client, query: &str, num_results: usize) -> Result<Vec<SearchResult>> {
    let encoded = urlencoding::encode(query);
    let search_url = format!("https://html.duckduckgo.com/html/?q={}", encoded);

    let resp = client.get(&search_url).await?;

    if resp.status >= 400 {
        anyhow::bail!("Search failed: HTTP {}", resp.status);
    }

    parse_results(&resp.body, num_results)
}

/// Parse DuckDuckGo HTML results page.
fn parse_results(html: &str, max: usize) -> Result<Vec<SearchResult>> {
    let doc = Html::parse_document(html);

    // DuckDuckGo HTML results are in <div class="result"> or <div class="web-result">
    let result_sel = Selector::parse(".result__body, .web-result__body").unwrap();
    let title_sel = Selector::parse(".result__a, .result__title a").unwrap();
    let snippet_sel = Selector::parse(".result__snippet").unwrap();

    let mut results = Vec::new();

    for element in doc.select(&result_sel) {
        if results.len() >= max {
            break;
        }
        if is_ad(&element) {
            continue;
        }

        let title = element
            .select(&title_sel)
            .next()
            .map(|el| el.text().collect::<String>().trim().to_string())
            .unwrap_or_default();

        let url = element
            .select(&title_sel)
            .next()
            .and_then(|el| el.value().attr("href"))
            .map(|href| clean_ddg_url(href))
            .unwrap_or_default();

        let snippet = element
            .select(&snippet_sel)
            .next()
            .map(|el| el.text().collect::<String>().trim().to_string())
            .unwrap_or_default();

        if !title.is_empty() && !url.is_empty() && !is_ad_link(&url) {
            results.push(SearchResult {
                title,
                url,
                snippet,
            });
        }
    }

    Ok(results)
}

/// Whether a result is a sponsored one: DuckDuckGo marks the result's
/// block `result--ad`.
fn is_ad(body: &scraper::ElementRef) -> bool {
    body.ancestors()
        .filter_map(scraper::ElementRef::wrap)
        .any(|e| e.value().classes().any(|c| c == "result--ad"))
}

/// An ad's click-tracking link (`duckduckgo.com/y.js?ad_domain=…`), in case
/// the markup changes.
fn is_ad_link(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|u| {
        u.host_str().is_some_and(|h| h == "duckduckgo.com" || h.ends_with(".duckduckgo.com"))
            && u.path() == "/y.js"
    })
}

/// DuckDuckGo wraps URLs in a redirect. Extract the actual URL.
fn clean_ddg_url(href: &str) -> String {
    // DDG HTML links look like: //duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com&rut=...
    if let Some(pos) = href.find("uddg=") {
        let encoded = &href[pos + 5..];
        let end = encoded.find('&').unwrap_or(encoded.len());
        if let Ok(decoded) = urlencoding::decode(&encoded[..end]) {
            return decoded.into_owned();
        }
    }
    // Fallback: return as-is
    href.to_string()
}

/// Format search results as markdown for the LLM.
pub fn format_results(results: &[SearchResult]) -> String {
    if results.is_empty() {
        return "No results found.".to_string();
    }

    let mut out = String::new();
    for (i, r) in results.iter().enumerate() {
        out.push_str(&format!(
            "{}. [{}]({})\n   {}\n\n",
            i + 1,
            r.title,
            r.url,
            r.snippet
        ));
    }
    out.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A results page with an ad first, as DuckDuckGo serves it.
    const WITH_AD: &str = r##"<div class="serp__results"><div class="results">
      <div class="result results_links results_links_deep result--ad ">
        <div class="links_main links_deep result__body">
          <h2 class="result__title"><a rel="nofollow" class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fduckduckgo.com%2Fy.js%3Fad_domain%3Dshoes.example%26ad_type%3Dtxad&amp;rut=1">Buy Shoes Now</a></h2>
          <a class="result__snippet" href="#">Sponsored.</a>
        </div>
      </div>
      <div class="result results_links results_links_deep web-result ">
        <div class="links_main links_deep result__body">
          <h2 class="result__title"><a rel="nofollow" class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fwww.runnersworld.com%2Fgear%2F&amp;rut=2">Best Running Shoes</a></h2>
          <a class="result__snippet" href="#">Tested by runners.</a>
        </div>
      </div>
    </div></div>"##;

    #[test]
    fn ads_are_skipped() {
        let r = parse_results(WITH_AD, 5).unwrap();
        assert_eq!(r.len(), 1, "{r:?}");
        assert_eq!(r[0].url, "https://www.runnersworld.com/gear/");
    }

    #[test]
    fn an_ad_link_is_skipped_without_the_ad_class() {
        let html = WITH_AD.replace("result--ad", "");
        let r = parse_results(&html, 5).unwrap();
        assert_eq!(r.len(), 1, "{r:?}");
        assert!(is_ad_link("https://duckduckgo.com/y.js?ad_domain=x"));
        assert!(!is_ad_link("https://duckduckgo.com/about"));
        assert!(!is_ad_link("https://example.com/y.js"));
    }
}
