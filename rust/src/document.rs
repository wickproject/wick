//! PDF and Office documents (Word, Excel, PowerPoint) as markdown or text.

use anyhow::Result;
use std::time::Duration;

use crate::extract::Format;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Pdf,
    Docx,
    Xlsx,
    Pptx,
    Doc,
    Xls,
    Ppt,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Pdf => "PDF",
            Kind::Docx | Kind::Doc => "Word document",
            Kind::Xlsx | Kind::Xls => "Excel workbook",
            Kind::Pptx | Kind::Ppt => "PowerPoint presentation",
        }
    }

    fn office(self) -> Option<office_oxide::DocumentFormat> {
        use office_oxide::DocumentFormat as F;
        Some(match self {
            Kind::Pdf => return None,
            Kind::Docx => F::Docx,
            Kind::Xlsx => F::Xlsx,
            Kind::Pptx => F::Pptx,
            Kind::Doc => F::Doc,
            Kind::Xls => F::Xls,
            Kind::Ppt => F::Ppt,
        })
    }
}

/// Documents bigger than this aren't converted: parsing holds the whole
/// file in memory, several times over.
pub const MAX_BYTES: usize = 100 * 1024 * 1024;

/// A conversion that takes longer than this (a pathological file) is
/// abandoned.
const TIMEOUT: Duration = Duration::from_secs(60);

/// Conversions running at once. An abandoned one keeps its slot until it
/// ends, so runaway files can't pile up threads and memory.
static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

/// Whether a response may be a document, from its Content-Type alone, so
/// the engine knows to keep the raw bytes for `detect`: a document type, or
/// a generic binary one (or none).
pub fn may_be_document(content_type: Option<&str>) -> bool {
    let mime = mime(content_type);
    by_mime(&mime).is_some() || generic(&mime)
}

/// The document a response holds, if any. The Content-Type must be a
/// document type or a generic binary one, and the bytes decide: servers
/// label a CSV `application/vnd.ms-excel`, or a .docx `application/msword`,
/// so a label alone isn't trusted.
/// - `%PDF-` near the start is a PDF.
/// - A ZIP is a Word, Excel or PowerPoint file when it holds that format's
///   main part, whose name is stored uncompressed in the ZIP.
/// - An OLE file (the pre-2007 formats) by its main stream's name, stored
///   in UTF-16, else by the Content-Type or an extension in `urls` (the
///   final and requested URLs).
pub fn detect(content_type: Option<&str>, urls: &[&url::Url], bytes: &[u8]) -> Option<Kind> {
    let mime = mime(content_type);
    let labeled = by_mime(&mime);
    if labeled.is_none() && !generic(&mime) {
        return None;
    }
    let has = |name: &[u8]| bytes.windows(name.len()).any(|w| w == name);
    if bytes[..bytes.len().min(1024)].windows(5).any(|w| w == b"%PDF-") {
        return Some(Kind::Pdf);
    }
    if bytes.starts_with(b"PK\x03\x04") {
        return if has(b"word/document.xml") {
            Some(Kind::Docx)
        } else if has(b"xl/workbook.xml") {
            Some(Kind::Xlsx)
        } else if has(b"ppt/presentation.xml") {
            Some(Kind::Pptx)
        } else {
            None
        };
    }
    if bytes.starts_with(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]) {
        let utf16 = |s: &str| s.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<u8>>();
        if has(&utf16("WordDocument")) {
            return Some(Kind::Doc);
        }
        if has(&utf16("PowerPoint Document")) {
            return Some(Kind::Ppt);
        }
        if has(&utf16("Workbook")) {
            return Some(Kind::Xls);
        }
        if let Some(k @ (Kind::Doc | Kind::Xls | Kind::Ppt)) = labeled {
            return Some(k);
        }
        return urls.iter().find_map(|u| match extension(u).as_str() {
            "doc" => Some(Kind::Doc),
            "xls" => Some(Kind::Xls),
            "ppt" => Some(Kind::Ppt),
            _ => None,
        });
    }
    None
}

fn extension(u: &url::Url) -> String {
    u.path()
        .rsplit('/')
        .next()
        .and_then(|f| f.rsplit_once('.'))
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default()
}

fn mime(content_type: Option<&str>) -> String {
    content_type
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

fn by_mime(mime: &str) -> Option<Kind> {
    Some(match mime {
        "application/pdf" | "application/x-pdf" => Kind::Pdf,
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => Kind::Docx,
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => Kind::Xlsx,
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => Kind::Pptx,
        "application/msword" => Kind::Doc,
        "application/vnd.ms-excel" => Kind::Xls,
        "application/vnd.ms-powerpoint" => Kind::Ppt,
        _ => return None,
    })
}

fn generic(mime: &str) -> bool {
    matches!(
        mime,
        "" | "application/octet-stream" | "binary/octet-stream" | "application/download"
            | "application/force-download" | "application/x-download"
    )
}

/// Whether a Chromium render is its PDF viewer's empty shell, which holds
/// none of the PDF's text: the PDF has to be downloaded and converted.
pub fn is_pdf_viewer(html: &str) -> bool {
    html.len() < 2048 && html.contains("<embed") && html.contains("type=\"application/pdf\"")
}

pub struct Converted {
    pub content: String,
    pub title: Option<String>,
}

/// Convert a document to markdown (`Format::Markdown`, and `Format::Html`,
/// since a document has no HTML of its own) or plain text.
pub async fn convert(kind: Kind, bytes: Vec<u8>, format: Format) -> Result<Converted> {
    if bytes.len() > MAX_BYTES {
        anyhow::bail!(
            "this {} is {} MB, over the {} MB Wick converts; use wick_fetch_to_file to save it",
            kind.name(),
            bytes.len() / (1024 * 1024),
            MAX_BYTES / (1024 * 1024)
        );
    }
    let text = format == Format::Text;
    let too_slow = || {
        anyhow::anyhow!(
            "converting this {} took over {} seconds; use wick_fetch_to_file to save it",
            kind.name(),
            TIMEOUT.as_secs()
        )
    };
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    let permit = tokio::time::timeout_at(deadline, SLOTS.acquire())
        .await
        .map_err(|_| too_slow())?
        .expect("the semaphore is never closed");
    // A thread of its own, not tokio's blocking pool: the runtime waits for
    // blocking tasks when it shuts down, so an abandoned conversion would
    // keep the CLI from exiting. A panic drops `tx`, which reads as failure.
    let (tx, rx) = tokio::sync::oneshot::channel();
    permit.forget();
    std::thread::spawn(move || {
        // Released when the thread ends, panicking or not.
        struct Slot;
        impl Drop for Slot {
            fn drop(&mut self) {
                SLOTS.add_permits(1);
            }
        }
        let _slot = Slot;
        let _ = tx.send(convert_blocking(kind, bytes, text));
    });
    let content = match tokio::time::timeout_at(deadline, rx).await {
        Ok(Ok(r)) => r?,
        Ok(Err(_)) => anyhow::bail!("this {} couldn't be read (the parser failed)", kind.name()),
        Err(_) => return Err(too_slow()),
    };
    let content = content.trim().to_string();
    if content.is_empty() {
        anyhow::bail!(
            "this {} has no text Wick can read: it may be scanned images, or encrypted",
            kind.name()
        );
    }
    // A spreadsheet's first heading is its first sheet's name ("Sheet1").
    let title = match kind {
        _ if text => None,
        Kind::Xlsx | Kind::Xls => None,
        _ => first_heading(&content),
    };
    Ok(Converted { content, title })
}

fn convert_blocking(kind: Kind, bytes: Vec<u8>, text: bool) -> Result<String> {
    match kind.office() {
        None => {
            let doc = pdf_oxide::PdfDocument::from_bytes(bytes)
                .map_err(|e| anyhow::anyhow!("this PDF couldn't be read: {e}"))?;
            let opts = pdf_oxide::converters::ConversionOptions::default();
            let pages = doc
                .page_count()
                .map_err(|e| anyhow::anyhow!("this PDF couldn't be read: {e}"))?;
            // Page by page, so one malformed page doesn't lose the rest.
            let pages = (0..pages).map(|i| {
                if text { doc.to_plain_text(i, &opts) } else { doc.to_markdown(i, &opts) }
            });
            join_pages(pages, if text { "\n\n---\n\n" } else { "\n---\n\n" })
        }
        Some(format) => {
            let doc = office_oxide::Document::from_reader(std::io::Cursor::new(bytes), format)
                .map_err(|e| anyhow::anyhow!("this {} couldn't be read: {e}", kind.name()))?;
            Ok(if text { doc.plain_text() } else { doc.to_markdown() })
        }
    }
}

/// Join converted pages, marking those that failed; an error only when
/// every page failed.
fn join_pages<E: std::fmt::Display>(
    pages: impl Iterator<Item = std::result::Result<String, E>>,
    separator: &str,
) -> Result<String> {
    let mut out = Vec::new();
    let mut last_err = None;
    let mut read = 0;
    for (i, page) in pages.enumerate() {
        match page {
            Ok(p) => {
                read += 1;
                out.push(p);
            }
            Err(e) => {
                out.push(format!("*[Page {} couldn't be read.]*", i + 1));
                last_err = Some(e);
            }
        }
    }
    match last_err {
        Some(e) if read == 0 => anyhow::bail!("this PDF couldn't be converted: {e}"),
        _ => Ok(out.join(separator)),
    }
}

/// The first markdown heading, as the document's title.
fn first_heading(md: &str) -> Option<String> {
    md.lines()
        .map(str::trim)
        .find(|l| l.starts_with('#'))
        .map(|l| l.trim_start_matches('#').trim().replace("**", ""))
        .filter(|t| !t.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> url::Url {
        url::Url::parse(s).unwrap()
    }

    const OLE: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];

    fn ole_with(stream: &str) -> Vec<u8> {
        let mut b = OLE.to_vec();
        b.extend(stream.encode_utf16().flat_map(u16::to_le_bytes));
        b
    }

    #[test]
    fn a_document_label_needs_matching_bytes() {
        let u = url("https://example.com/report");
        assert_eq!(detect(Some("application/pdf"), &[&u], b"%PDF-1.7"), Some(Kind::Pdf));
        assert_eq!(detect(Some("Application/PDF; charset=binary"), &[&u], b"\r\n%PDF-1.4"), Some(Kind::Pdf));
        // A CSV served as an Excel file, an RTF as a Word one: not documents.
        assert_eq!(detect(Some("application/vnd.ms-excel"), &[&u], b"state,population\nCO,5.8"), None);
        assert_eq!(detect(Some("application/msword"), &[&u], b"{\\rtf1\\ansi"), None);
        // The bytes decide which format: a .docx labeled as an old Word file.
        assert_eq!(detect(Some("application/msword"), &[&u], b"PK\x03\x04..word/document.xml"), Some(Kind::Docx));
        // A page is never a document, whatever its bytes.
        assert_eq!(detect(Some("text/html"), &[&u], b"%PDF-1.7"), None);
    }

    #[test]
    fn generic_binaries_are_detected_by_content() {
        let dl = url("https://bucket.s3.amazonaws.com/abc123?X-Amz-Signature=x");
        let bin = Some("application/octet-stream");
        assert_eq!(detect(bin, &[&dl], b"%PDF-1.4\n"), Some(Kind::Pdf));
        assert_eq!(detect(None, &[&dl], b"PK\x03\x04....word/document.xml"), Some(Kind::Docx));
        assert_eq!(detect(bin, &[&dl], b"PK\x03\x04....xl/workbook.xml"), Some(Kind::Xlsx));
        assert_eq!(detect(bin, &[&dl], b"PK\x03\x04....ppt/presentation.xml"), Some(Kind::Pptx));
        assert_eq!(detect(bin, &[&dl], b"PK\x03\x04....src/main.rs"), None);
        assert_eq!(detect(bin, &[&dl], &ole_with("WordDocument")), Some(Kind::Doc));
        assert_eq!(detect(bin, &[&dl], &ole_with("Workbook")), Some(Kind::Xls));
        assert_eq!(detect(bin, &[&dl], &ole_with("PowerPoint Document")), Some(Kind::Ppt));
        // An OLE file with no telling stream: the requested URL's extension.
        let asked = url("https://x.org/files/old.XLS");
        assert_eq!(detect(bin, &[&dl, &asked], &OLE), Some(Kind::Xls));
        assert_eq!(detect(bin, &[&url("https://x.org/setup.msi")], &OLE), None);
    }

    #[test]
    fn recognizes_chromiums_pdf_viewer() {
        let shell = r#"<html><head></head><body style="margin:0px"><embed name="4AD9" width="100%" height="100%" src="about:blank" type="application/pdf" internalid="4AD9"></body></html>"#;
        assert!(is_pdf_viewer(shell));
        assert!(!is_pdf_viewer("<html><body><p>See the <a href=\"a.pdf\">PDF</a></p></body></html>"));
    }

    #[test]
    fn keeps_bytes_only_for_possible_documents() {
        assert!(may_be_document(Some("application/pdf")));
        assert!(may_be_document(Some("application/octet-stream")));
        assert!(may_be_document(None));
        assert!(!may_be_document(Some("text/html; charset=utf-8")));
        assert!(!may_be_document(Some("image/png")));
    }

    #[test]
    fn a_bad_page_doesnt_lose_the_others() {
        let pages = vec![Ok("one".to_string()), Err("broken font"), Ok("three".to_string())];
        let out = join_pages(pages.into_iter(), "\n---\n").unwrap();
        assert_eq!(out, "one\n---\n*[Page 2 couldn't be read.]*\n---\nthree");
        let none: Vec<std::result::Result<String, &str>> = vec![Err("a"), Err("b")];
        assert!(join_pages(none.into_iter(), "\n").is_err());
    }

    #[test]
    fn title_is_the_first_heading() {
        assert_eq!(first_heading("intro\n\n## **Attention** Is All\n# Later").as_deref(), Some("Attention Is All"));
        assert_eq!(first_heading("no headings"), None);
    }

    /// A one-page PDF with a heading-sized line and a body line, with a
    /// correct cross-reference table.
    fn tiny_pdf() -> Vec<u8> {
        let stream = "BT /F1 24 Tf 72 720 Td (Quarterly Report) Tj ET\nBT /F1 12 Tf 72 690 Td (Revenue grew in every region.) Tj ET\n";
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>".to_string(),
            format!("<< /Length {} >>\nstream\n{stream}endstream", stream.len()),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
        ];
        let mut pdf = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (i, o) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.extend(format!("{} 0 obj\n{o}\nendobj\n", i + 1).bytes());
        }
        let xref = pdf.len();
        pdf.extend(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).bytes());
        for off in offsets {
            pdf.extend(format!("{off:010} 00000 n \n").bytes());
        }
        pdf.extend(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1).bytes());
        pdf
    }

    #[tokio::test]
    async fn converts_a_pdf() {
        let md = convert(Kind::Pdf, tiny_pdf(), Format::Markdown).await.unwrap();
        assert!(md.content.contains("Revenue grew in every region."), "{}", md.content);
        let text = convert(Kind::Pdf, tiny_pdf(), Format::Text).await.unwrap();
        assert!(text.content.contains("Quarterly Report"), "{}", text.content);
        assert!(text.title.is_none());
    }

    #[tokio::test]
    async fn an_oversized_document_is_refused_before_parsing() {
        let r = convert(Kind::Pdf, vec![0; MAX_BYTES + 1], Format::Markdown).await;
        assert!(r.err().unwrap().to_string().contains("wick_fetch_to_file"));
    }

    #[tokio::test]
    async fn a_broken_document_is_an_error_not_a_panic() {
        for kind in [Kind::Pdf, Kind::Docx, Kind::Xls] {
            let r = convert(kind, b"%PDF-1.4 garbage PK\x03\x04".to_vec(), Format::Markdown).await;
            assert!(r.is_err(), "{kind:?}");
        }
    }
}
