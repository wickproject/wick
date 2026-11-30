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
pub fn extract(
    html: &str,
    _url: &url::Url,
    format: Format,
    main_content: bool,
) -> Result<Extracted> {
    let title = extract_title(html);
    let main = if main_content && matches!(format, Format::Markdown | Format::Text) {
        main_html(html)
    } else {
        None
    };

    match format {
        Format::Html => Ok(Extracted {
            content: html.to_string(),
            title,
        }),
        Format::Text => Ok(Extracted {
            content: with_safety_net(main.as_deref(), html, |h| Ok(strip_tags(h)))?,
            title,
        }),
        Format::Markdown => {
            let md = with_safety_net(main.as_deref(), html, to_markdown)?;
            let content = match &title {
                Some(t) => format!("# {}\n\n{}", t, md.trim()),
                None => md.trim().to_string(),
            };
            Ok(Extracted { content, title })
        }
        Format::Raw => {
            unreachable!("Format::Raw must be handled via fetch::fetch_raw, not extract::extract")
        }
    }
}

/// Convert the main content, or the whole page when there's none. A cut
/// that leaves almost nothing of a big page is more likely a wrong guess
/// than the content, so the whole page is used then too.
fn with_safety_net(
    main: Option<&str>,
    html: &str,
    convert: impl Fn(&str) -> Result<String>,
) -> Result<String> {
    let Some(m) = main else { return convert(html) };
    let out = convert(m)?;
    let chars = |s: &str| s.trim().chars().count();
    let out_chars = chars(&out);
    if out_chars >= 1500 {
        return Ok(out);
    }
    let full = convert(html)?;
    Ok(if out_chars * 6 < chars(&full) {
        full
    } else {
        out
    })
}

/// The page's main content as HTML, or None to keep the whole page.
///
/// Pages that list several items (a news home page has dozens of
/// `<article>` elements) keep everything: there's no single main content,
/// and what an agent wants there is every headline and link. A page that
/// declares itself an article, with one `<article>` holding most of the
/// text (the rest being, say, comments as `<article>`s), isn't a listing.
/// Otherwise Mozilla's Readability algorithm (dom_smoothie) finds the
/// content:
/// - a single `<main>` barely bigger than Readability's article is used
///   as is: Readability sometimes drops a lead section (MDN's
///   introduction) that `<main>` keeps;
/// - otherwise Readability's article, but only on a page that says it is
///   one (og:type article, a schema.org Article type, or one `<article>`),
///   since Readability also finds an "article" in a home page's blurbs;
/// - anything else keeps the whole page.
///
/// Readability gets no document URL, so it leaves links as the page wrote
/// them, as the whole-page path does (with a URL it would resolve them
/// against the requested URL, which is wrong after a redirect).
fn main_html(html: &str) -> Option<String> {
    let doc = scraper::Html::parse_document(html);
    // Sizes count non-whitespace characters, not words: Chinese, Japanese
    // and Thai don't put spaces between words.
    let size = |s: &str| s.chars().filter(|c| !c.is_whitespace()).count();
    let article_sel = scraper::Selector::parse("article").ok()?;
    // Top-level <article>s only: one nested in another is part of it.
    let article_sizes: Vec<usize> = doc
        .select(&article_sel)
        .filter(|a| {
            !a.ancestors()
                .filter_map(scraper::ElementRef::wrap)
                .any(|p| p.value().name() == "article")
        })
        .map(|a| a.text().map(size).sum())
        .collect();
    let declared = declares_article(&doc);
    if article_sizes.len() >= 2 {
        let total: usize = article_sizes.iter().sum();
        let top = article_sizes.iter().copied().max().unwrap_or(0);
        let one_dominates = top * 10 >= total * 6;
        if !(declared && one_dominates) {
            return None;
        }
    }
    let mut r = dom_smoothie::Readability::new(html, None, None).ok()?;
    if !r.is_probably_readable() {
        return None;
    }
    let article = r.parse().ok()?;
    let readable_size = size(&article.text_content);
    if readable_size < 250 {
        return None;
    }
    let main_sel = scraper::Selector::parse("main, [role=main]").ok()?;
    let mains: Vec<_> = doc.select(&main_sel).collect();
    if let [main] = mains.as_slice() {
        let junk_sel = scraper::Selector::parse("script, style, noscript, template").ok()?;
        let all: usize = main.text().map(size).sum();
        let junk: usize = main
            .select(&junk_sel)
            .flat_map(|e| e.text())
            .map(size)
            .sum();
        let main_size = all.saturating_sub(junk);
        if main_size >= readable_size && main_size * 4 <= readable_size * 5 {
            return Some(main.html());
        }
    }
    (article_sizes.len() == 1 || declared).then(|| article.content.to_string())
}

/// Whether the page says it's an article: `og:type` "article", or a
/// schema.org article type in its JSON-LD (a string or array `@type`,
/// anywhere in the document, `@graph` included).
fn declares_article(doc: &scraper::Html) -> bool {
    const TYPES: [&str; 7] = [
        "Article",
        "NewsArticle",
        "BlogPosting",
        "TechArticle",
        "ScholarlyArticle",
        "Report",
        "LiveBlogPosting",
    ];
    let og = scraper::Selector::parse(r#"meta[property="og:type"], meta[name="og:type"]"#).ok();
    if og.is_some_and(|s| {
        doc.select(&s)
            .filter_map(|m| m.value().attr("content"))
            .any(|c| c.trim().eq_ignore_ascii_case("article"))
    }) {
        return true;
    }
    fn has_type(v: &serde_json::Value, depth: usize) -> bool {
        if depth > 8 {
            return false;
        }
        match v {
            serde_json::Value::Object(o) => {
                let typed = match o.get("@type") {
                    Some(serde_json::Value::String(t)) => TYPES.contains(&t.as_str()),
                    Some(serde_json::Value::Array(ts)) => ts
                        .iter()
                        .any(|t| t.as_str().is_some_and(|t| TYPES.contains(&t))),
                    _ => false,
                };
                typed || o.values().any(|v| has_type(v, depth + 1))
            }
            serde_json::Value::Array(a) => a.iter().any(|v| has_type(v, depth + 1)),
            _ => false,
        }
    }
    let ld = scraper::Selector::parse(r#"script[type="application/ld+json"]"#).ok();
    ld.is_some_and(|s| {
        doc.select(&s).any(|e| {
            let json: String = e.text().collect();
            serde_json::from_str::<serde_json::Value>(json.trim()).is_ok_and(|v| has_type(&v, 0))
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

/// Extract title from <title> tag. ASCII lowercasing keeps every byte
/// offset, so the offsets found in the copy slice the original safely.
fn extract_title(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let open = lower.find("<title")?;
    let start = open + lower[open..].find('>')? + 1;
    let end = lower[start..].find("</title>").map(|i| i + start)?;
    let title = html[start..end].trim().to_string();
    if title.is_empty() {
        None
    } else {
        Some(title)
    }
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
            .map(|i| {
                format!(
                "<p>In paragraph {i}, the {word} discussion continues, covering details, examples, \
                 trade-offs and caveats, so that a reader following along can see why it matters, \
                 what changed, and how the pieces fit together.</p>"
            )
            })
            .collect()
    }

    /// Site chrome the way it really looks: lists of links.
    fn links(n: usize, word: &str) -> String {
        let items: String = (0..n)
            .map(|i| format!("<li><a href=\"/{word}/{i}\">{word} {i}</a></li>"))
            .collect();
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
    fn prose_without_spaces_is_still_an_article() {
        // Paragraphs over Readability's 140-character minimum, as a real
        // article's are.
        let sentence = "本文は日本語で書かれた記事であり、単語の間に空白はありません。それでも、読者にとっては十分な長さの内容です。";
        let para = format!("<p>{}</p>", sentence.repeat(3));
        let html = format!(
            r#"<html><head><title>記事</title><meta property="og:type" content="article"></head><body>
            <div class="menu">{}</div><div class="story">{}</div></body></html>"#,
            links(30, "menuword"),
            para.repeat(20)
        );
        let main = md(&html, true);
        assert!(main.contains("本文は"));
        assert!(!main.contains("menuword"), "{main}");
    }

    #[test]
    fn a_listing_keeps_everything() {
        let items: String = (0..5)
            .map(|i| {
                format!(
                    "<article><h2><a href=\"/s{i}\">Headline {i}</a></h2>{}</article>",
                    prose(2, "blurb")
                )
            })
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
    fn a_post_with_comment_articles_is_still_an_article() {
        let comments: String = (0..4)
            .map(|i| {
                format!("<article class=\"comment\"><p>Comment {i} says thanks.</p></article>")
            })
            .collect();
        let html = format!(
            r#"<html><head><title>Post</title><script type="application/ld+json">{{"@graph":[{{"@type":["BlogPosting"]}}]}}</script></head><body>
            <div class="menu">{}</div><article><h1>Post</h1>{}</article>{comments}</body></html>"#,
            links(30, "menuword"),
            prose(25, "storyword")
        );
        let main = md(&html, true);
        assert!(main.contains("storyword"));
        assert!(!main.contains("menuword"), "{main}");
    }

    #[test]
    fn a_tiny_cut_of_a_big_page_falls_back_to_the_whole_page() {
        let page = format!("<p>keepword</p>{}", prose(20, "outsideword"));
        let fragment = "<p>keepword</p>";
        let text = |h: &str| Ok(strip_tags(h));
        for convert in [&text as &dyn Fn(&str) -> Result<String>, &to_markdown] {
            let out = with_safety_net(Some(fragment), &page, convert).unwrap();
            assert!(out.contains("outsideword"), "{out}");
        }
    }

    #[test]
    fn the_safety_net_counts_characters_not_bytes() {
        // 600 characters is 1,800 bytes of Japanese: still a tiny cut of a
        // 10,000-character page.
        let fragment = format!("<p>{}</p>", "記".repeat(600));
        let page = format!("{fragment}<p>{}</p><p>outsideword</p>", "外".repeat(9400));
        let text = |h: &str| Ok(strip_tags(h));
        let out = with_safety_net(Some(&fragment), &page, text).unwrap();
        assert!(out.contains("outsideword"));
    }

    #[test]
    fn a_small_page_keeps_its_cut() {
        // Under 1,500 characters but not under 1/6 of the page: a real cut.
        let page = format!("{}<p>chromeword</p>", prose(2, "keepword"));
        let fragment = prose(2, "keepword");
        let out = with_safety_net(Some(&fragment), &page, to_markdown).unwrap();
        assert!(!out.contains("chromeword"), "{out}");
    }

    #[test]
    fn title_survives_non_ascii_before_it() {
        let html = "<html><head><meta name=\"x\" content=\"İİİ\"><title>Ok</title></head></html>";
        assert_eq!(extract_title(html).as_deref(), Some("Ok"));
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
