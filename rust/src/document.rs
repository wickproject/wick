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

/// Conversion runs on a blocking thread; one that takes longer than this
/// (a pathological file) is abandoned.
const TIMEOUT: Duration = Duration::from_secs(60);

/// Whether a response may be a document, from its Content-Type alone, so
/// the engine knows to keep the raw bytes: a document type, or a generic
/// binary one (or none) that `detect` then checks by content.
pub fn may_be_document(content_type: Option<&str>) -> bool {
    let mime = mime(content_type);
    by_mime(&mime).is_some() || generic(&mime)
}

/// The document a response holds, if any: by Content-Type, or for a
/// generic binary type (`application/octet-stream`, none at all) by its
/// leading bytes and, where those are ambiguous (a ZIP or an OLE file can
/// be many things), the URL's extension.
pub fn detect(content_type: Option<&str>, url: &url::Url, bytes: &[u8]) -> Option<Kind> {
    let mime = mime(content_type);
    if let Some(k) = by_mime(&mime) {
        return Some(k);
    }
    if !generic(&mime) {
        return None;
    }
    if bytes.starts_with(b"%PDF-") {
        return Some(Kind::Pdf);
    }
    let ext = url
        .path()
        .rsplit('/')
        .next()
        .and_then(|f| f.rsplit_once('.'))
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    if bytes.starts_with(b"PK\x03\x04") {
        // An OOXML package names its main part in the ZIP directory.
        let has = |name: &[u8]| bytes.windows(name.len()).any(|w| w == name);
        return match ext.as_str() {
            "docx" if has(b"word/") => Some(Kind::Docx),
            "xlsx" if has(b"xl/") => Some(Kind::Xlsx),
            "pptx" if has(b"ppt/") => Some(Kind::Pptx),
            _ => None,
        };
    }
    if bytes.starts_with(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]) {
        return match ext.as_str() {
            "doc" => Some(Kind::Doc),
            "xls" => Some(Kind::Xls),
            "ppt" => Some(Kind::Ppt),
            _ => None,
        };
    }
    None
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
    // A panic in a parser stays on its thread and comes back as an error.
    let job = tokio::task::spawn_blocking(move || convert_blocking(kind, bytes, text));
    let content = match tokio::time::timeout(TIMEOUT, job).await {
        Ok(Ok(r)) => r?,
        Ok(Err(_)) => anyhow::bail!("this {} couldn't be read (the parser failed)", kind.name()),
        Err(_) => anyhow::bail!(
            "converting this {} took over {} seconds; use wick_fetch_to_file to save it",
            kind.name(),
            TIMEOUT.as_secs()
        ),
    };
    let content = content.trim().to_string();
    if content.is_empty() {
        anyhow::bail!(
            "this {} has no text Wick can read: it may be scanned images, or encrypted",
            kind.name()
        );
    }
    let title = if text { None } else { first_heading(&content) };
    Ok(Converted { content, title })
}

fn convert_blocking(kind: Kind, bytes: Vec<u8>, text: bool) -> Result<String> {
    match kind.office() {
        None => {
            let doc = pdf_oxide::PdfDocument::from_bytes(bytes)
                .map_err(|e| anyhow::anyhow!("this PDF couldn't be read: {e}"))?;
            let opts = pdf_oxide::converters::ConversionOptions::default();
            let out = if text { doc.to_plain_text_all(&opts) } else { doc.to_markdown_all(&opts) };
            out.map_err(|e| anyhow::anyhow!("this PDF couldn't be converted: {e}"))
        }
        Some(format) => {
            let doc = office_oxide::Document::from_reader(std::io::Cursor::new(bytes), format)
                .map_err(|e| anyhow::anyhow!("this {} couldn't be read: {e}", kind.name()))?;
            Ok(if text { doc.plain_text() } else { doc.to_markdown() })
        }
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

    #[test]
    fn detects_by_content_type() {
        let u = url("https://example.com/report");
        assert_eq!(detect(Some("application/pdf"), &u, b""), Some(Kind::Pdf));
        assert_eq!(detect(Some("Application/PDF; charset=binary"), &u, b""), Some(Kind::Pdf));
        assert_eq!(
            detect(
                Some("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"),
                &u,
                b""
            ),
            Some(Kind::Xlsx)
        );
        assert_eq!(detect(Some("text/html"), &u, b"%PDF-1.7"), None);
    }

    #[test]
    fn detects_generic_binaries_by_content() {
        assert_eq!(detect(Some("application/octet-stream"), &url("https://x.org/dl?id=4"), b"%PDF-1.4\n"), Some(Kind::Pdf));
        assert_eq!(detect(None, &url("https://x.org/a.docx"), b"PK\x03\x04....word/document.xml"), Some(Kind::Docx));
        // A ZIP that isn't the package its name claims, or has no Office name.
        assert_eq!(detect(None, &url("https://x.org/a.docx"), b"PK\x03\x04....src/main.rs"), None);
        assert_eq!(detect(None, &url("https://x.org/a.zip"), b"PK\x03\x04....word/document.xml"), None);
        let ole = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1, 0];
        assert_eq!(detect(Some("application/octet-stream"), &url("https://x.org/b.XLS"), &ole), Some(Kind::Xls));
        assert_eq!(detect(Some("application/octet-stream"), &url("https://x.org/b.msi"), &ole), None);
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
