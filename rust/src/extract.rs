use anyhow::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Markdown,
    Html,
    Text,
    /// Raw response bytes — no extraction, no transcoding. Used for binary
    /// content (PDFs, archives, images). Callers must take the raw-bytes
    /// path through `fetch::fetch_raw`; calling `extract()` with `Raw`
    /// is a programming error and panics.
    Raw,
}

impl Format {
    pub fn from_str(s: &str) -> Self {
        match s {
            "html" => Self::Html,
            "text" => Self::Text,
            "raw" => Self::Raw,
            _ => Self::Markdown,
        }
    }
}

pub struct Extracted {
    pub content: String,
    pub title: Option<String>,
}

/// Convert raw HTML to the requested format. With `main_content`, markdown
/// and text keep only the page's main content (see [`main_html`]); `html`
/// always returns the whole page.
pub fn extract(html: &str, url: &url::Url, format: Format, main_content: bool) -> Result<Extracted> {
    let title = extract_title(html);
    let main = if main_content && matches!(format, Format::Markdown | Format::Text) {
        main_html(html, url)
    } else {
        None
    };

    match format {
        Format::Html => Ok(Extracted {
            content: html.to_string(),
            title,
        }),
        Format::Text => Ok(Extracted {
            content: strip_tags(main.as_deref().unwrap_or(html)),
            title,
        }),
        Format::Markdown => {
            let md = match main.as_deref() {
                Some(m) => {
                    let main_md = to_markdown(m)?;
                    // Safety net: a cut that leaves almost nothing of a big
                    // page is more likely a wrong guess than the content.
                    let full_md = to_markdown(html)?;
                    if main_md.trim().len() < 1500 && main_md.len() * 6 < full_md.len() {
                        full_md
                    } else {
                        main_md
                    }
                }
                None => to_markdown(html)?,
            };
            let content = match &title {
                Some(t) => format!("# {}\n\n{}", t, md.trim()),
                None => md.trim().to_string(),
            };
            Ok(Extracted { content, title })
        }
        Format::Raw => unreachable!(
            "Format::Raw must be handled via fetch::fetch_raw, not extract::extract"
        ),
    }
}

/// The page's main content as HTML, or None to keep the whole page.
///
/// Pages that list several items (a news home page has dozens of
/// `<article>` elements) keep everything: there's no single main content,
/// and what an agent wants there is every headline and link. Otherwise
/// Mozilla's Readability algorithm (dom_smoothie) finds the content:
/// - a single `<main>` barely bigger than Readability's article is used
///   as is: Readability sometimes drops a lead section (MDN's
///   introduction) that `<main>` keeps;
/// - otherwise Readability's article, but only on a page that says it is
///   one (og:type article, a schema.org Article type, or one `<article>`),
///   since Readability also finds an "article" in a home page's blurbs;
/// - anything else keeps the whole page.
fn main_html(html: &str, url: &url::Url) -> Option<String> {
    let doc = scraper::Html::parse_document(html);
    let article_sel = scraper::Selector::parse("article").ok()?;
    let article_elements = doc.select(&article_sel).count();
    if article_elements >= 2 {
        return None;
    }
    let mut r = dom_smoothie::Readability::new(html, Some(url.as_str()), None).ok()?;
    if !r.is_probably_readable() {
        return None;
    }
    let article = r.parse().ok()?;
    let words = |s: &str| s.split_whitespace().count();
    let article_words = words(&article.text_content);
    if article_words < 50 {
        return None;
    }
    let main_sel = scraper::Selector::parse("main, [role=main]").ok()?;
    let mains: Vec<_> = doc.select(&main_sel).collect();
    if let [main] = mains.as_slice() {
        let junk_sel = scraper::Selector::parse("script, style, noscript, template").ok()?;
        let all: usize = main.text().map(words).sum();
        let junk: usize = main.select(&junk_sel).flat_map(|e| e.text()).map(words).sum();
        let main_words = all.saturating_sub(junk);
        if main_words >= article_words && main_words * 4 <= article_words * 5 {
            return Some(main.html());
        }
    }
    (article_elements == 1 || declares_article(&doc)).then(|| article.content.to_string())
}

/// Whether the page says it's an article: `og:type` "article", or a
/// schema.org article type in its JSON-LD.
fn declares_article(doc: &scraper::Html) -> bool {
    const TYPES: [&str; 7] = [
        "Article", "NewsArticle", "BlogPosting", "TechArticle",
        "ScholarlyArticle", "Report", "LiveBlogPosting",
    ];
    let og = scraper::Selector::parse(r#"meta[property="og:type"]"#).ok();
    if og.is_some_and(|s| {
        doc.select(&s)
            .filter_map(|m| m.value().attr("content"))
            .any(|c| c.trim().eq_ignore_ascii_case("article"))
    }) {
        return true;
    }
    let ld = scraper::Selector::parse(r#"script[type="application/ld+json"]"#).ok();
    ld.is_some_and(|s| {
        doc.select(&s).any(|e| {
            let json: String = e.text().collect();
            TYPES.iter().any(|t| {
                json.contains(&format!("\"@type\":\"{t}\""))
                    || json.contains(&format!("\"@type\": \"{t}\""))
            })
        })
    })
}

/// Quick tag stripping for text output.
fn strip_tags(html: &str) -> String {
    let mut result = String::with_capacity(html.len() / 4);
    let mut in_tag = false;
    for c in html.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => result.push(c),
            _ => {}
        }
    }
    result
}

/// Extract title from <title> tag.
fn extract_title(html: &str) -> Option<String> {
    let lower = html.to_lowercase();
    let start = lower.find("<title")?.checked_add(lower[lower.find("<title")?..].find('>')? + 1)?;
    let end = lower[start..].find("</title>").map(|i| i + start)?;
    let title = html[start..end].trim().to_string();
    if title.is_empty() { None } else { Some(title) }
}

fn to_markdown(html: &str) -> Result<String> {
    let converter = htmd::HtmlToMarkdown::builder()
        .skip_tags(vec!["script", "style", "nav", "header", "footer", "aside"])
        .build();
    Ok(converter.convert(html)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Prose the way Readability expects it: varied sentences with commas.
    fn prose(n: usize, word: &str) -> String {
        (0..n)
            .map(|i| format!(
                "<p>In paragraph {i}, the {word} discussion continues, covering details, examples, \
                 trade-offs and caveats, so that a reader following along can see why it matters, \
                 what changed, and how the pieces fit together.</p>"
            ))
            .collect()
    }

    /// Site chrome the way it really looks: lists of links.
    fn links(n: usize, word: &str) -> String {
        let items: String = (0..n).map(|i| format!("<li><a href=\"/{word}/{i}\">{word} {i}</a></li>")).collect();
        format!("<ul>{items}</ul>")
    }

    fn md(html: &str, main: bool) -> String {
        let url = url::Url::parse("https://example.com/post").unwrap();
        extract(html, &url, Format::Markdown, main).unwrap().content
    }

    #[test]
    fn an_article_page_drops_site_chrome() {
        let html = format!(
            r#"<html><head><title>Post</title><meta property="og:type" content="article"></head><body>
            <div class="menu">{}</div>
            <div class="story"><h1>Post</h1>{}</div>
            <div class="related">{}</div></body></html>"#,
            links(30, "menuword"),
            prose(25, "storyword"),
            links(15, "relatedword")
        );
        let main = md(&html, true);
        assert!(main.contains("storyword"));
        assert!(!main.contains("menuword"), "{main}");
        assert!(md(&html, false).contains("menuword"));
    }

    #[test]
    fn a_listing_keeps_everything() {
        let items: String = (0..5)
            .map(|i| format!("<article><h2><a href=\"/s{i}\">Headline {i}</a></h2>{}</article>", prose(2, "blurb")))
            .collect();
        let html = format!(
            r#"<html><head><title>Home</title><meta property="og:type" content="article"></head><body>{items}</body></html>"#
        );
        let main = md(&html, true);
        for i in 0..5 {
            assert!(main.contains(&format!("Headline {i}")), "{main}");
        }
    }

    #[test]
    fn an_undeclared_page_keeps_everything() {
        // A readable article, but nothing says it's one and there's no
        // tight <main>: keep it all.
        let html = format!(
            "<html><head><title>Page</title></head><body><div>{}</div><div>{}</div></body></html>",
            links(30, "sidebarword"),
            prose(25, "bodyword")
        );
        assert!(md(&html, true).contains("sidebarword"));
    }

    #[test]
    fn a_tight_main_is_used_whole() {
        let html = format!(
            r#"<html><head><title>Doc</title></head><body><div class="nav">{}</div>
            <main><section><p>Leadword introduction, which states what this page covers.</p></section>
            <section><h2>Syntax</h2>{}</section></main></body></html>"#,
            links(30, "navword"),
            prose(25, "docword")
        );
        let main = md(&html, true);
        assert!(main.contains("Leadword"), "{main}");
        assert!(!main.contains("navword"), "{main}");
    }
}
