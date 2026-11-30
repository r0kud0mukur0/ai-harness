//! Plain-text extraction from uploads, pure Rust: PDF (pdf-extract), DOCX
//! (zip + quick-xml), HTML (the tools.rs reader), and anything UTF-8
//! (Markdown, text, code, CSV, JSON…). Images are stored but not extracted.

use std::io::Read;

use anyhow::{Context, bail};

pub const MAX_DOCX_XML_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_EXTRACTED_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_PAGES: usize = 2_000;
pub const MAX_CHUNKS: usize = 8_192;

pub fn image_mime(head: &[u8]) -> Option<&'static str> {
    if head.starts_with(b"\x89PNG\r\n\x1a\n") { Some("image/png") }
    else if head.starts_with(&[0xff, 0xd8, 0xff]) { Some("image/jpeg") }
    else if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") { Some("image/gif") }
    else if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" { Some("image/webp") }
    else if head.len() >= 12 && &head[4..8] == b"ftyp" && matches!(&head[8..12], b"heic" | b"heix" | b"mif1") { Some("image/heic") }
    else { None }
}

/// What an upload is, decided from its name, declared type and first bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Pdf,
    Docx,
    Html,
    Text,
    Image,
}

impl Format {
    pub fn kind(self) -> &'static str {
        if self == Format::Image { "image" } else { "document" }
    }
}

const TEXT_EXT: &[&str] = &[
    "txt", "md", "markdown", "rst", "org", "csv", "tsv", "json", "jsonl", "yaml", "yml", "toml", "ini", "cfg", "conf",
    "xml", "log", "tex", "rs", "py", "js", "mjs", "ts", "tsx", "jsx", "swift", "kt", "java", "c", "h", "cpp", "hpp",
    "cc", "cs", "go", "rb", "php", "sh", "bash", "zsh", "ps1", "sql", "css", "scss", "vue", "svelte", "lua", "r",
    "m", "scala", "dart", "zig", "nix", "dockerfile", "makefile", "gradle", "env", "srt", "vtt",
];

pub fn detect(name: &str, mime: &str, head: &[u8]) -> anyhow::Result<Format> {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    let mime = mime.to_ascii_lowercase();
    if head.starts_with(b"%PDF") {
        return Ok(Format::Pdf);
    }
    if image_mime(head).is_some() {
        return Ok(Format::Image);
    }
    if head.starts_with(b"PK\x03\x04") && (ext == "docx" || mime.contains("wordprocessingml")) {
        return Ok(Format::Docx);
    }
    if ext == "html" || ext == "htm" || mime.starts_with("text/html") {
        return Ok(Format::Html);
    }
    let textual = TEXT_EXT.contains(&ext.as_str()) || mime.starts_with("text/") || mime.contains("json") || mime.contains("xml");
    // Unknown extension: accept it if it decodes as UTF-8 and has no NULs.
    if textual || (std::str::from_utf8(head).is_ok_and(|s| !s.contains('\0')) && !head.is_empty()) {
        return Ok(Format::Text);
    }
    bail!("unsupported file type (supported: PDF, DOCX, HTML, Markdown, text and code files, PNG/JPEG/GIF/WebP/HEIC images)")
}

/// Extracted text as pages (one entry for formats without pages).
pub fn extract(format: Format, bytes: &[u8]) -> anyhow::Result<Vec<String>> {
    let pages = match format {
        Format::Pdf => pdf(bytes)?,
        Format::Docx => vec![docx(bytes)?],
        Format::Html => vec![crate::tools::html_to_text(&String::from_utf8_lossy(bytes)).1],
        Format::Text => vec![String::from_utf8_lossy(bytes).trim_start_matches('\u{feff}').to_string()],
        Format::Image => vec![],
    };
    validate_pages(&pages)?;
    let pages = pages.into_iter().map(|p| tidy(&p)).collect::<Vec<_>>();
    validate_pages(&pages)?;
    Ok(pages)
}

pub fn validate_pages(pages: &[String]) -> anyhow::Result<()> {
    if pages.len() > MAX_PAGES { bail!("document exceeds the {MAX_PAGES} page limit"); }
    let bytes = pages.iter().try_fold(pages.len().saturating_sub(1) * 3, |total, page| total.checked_add(page.len()));
    if bytes.is_none_or(|n| n > MAX_EXTRACTED_BYTES) { bail!("extracted document exceeds the {MAX_EXTRACTED_BYTES} byte limit"); }
    Ok(())
}

fn pdf(bytes: &[u8]) -> anyhow::Result<Vec<String>> {
    // pdf-extract can panic on malformed files; contain it.
    // The output limit does not bound the PDF parser's internal allocations.
    let r = std::panic::catch_unwind(|| pdf_extract::extract_text_from_mem_by_pages(bytes));
    match r {
        Ok(Ok(pages)) => Ok(pages),
        Ok(Err(e)) => bail!("could not read the PDF: {e}"),
        Err(_) => bail!("could not read the PDF (the parser crashed on this file)"),
    }
}

fn docx(bytes: &[u8]) -> anyhow::Result<String> {
    use quick_xml::events::Event;
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes)).context("not a valid DOCX (zip) file")?;
    let entry = zip.by_name("word/document.xml").context("DOCX has no word/document.xml")?;
    if entry.size() > MAX_DOCX_XML_BYTES as u64 { bail!("DOCX document.xml exceeds the 64 MiB limit"); }
    let xml = read_xml(entry, MAX_DOCX_XML_BYTES)?;
    let mut reader = quick_xml::Reader::from_str(&xml);
    let mut out = String::new();
    let mut in_text = false;
    loop {
        match reader.read_event()? {
            Event::Start(e) if e.name().as_ref() == "w:t" => in_text = true,
            Event::End(e) => match e.name().as_ref() {
                "w:t" => in_text = false,
                "w:p" => out.push('\n'),
                "w:tc" => out.push('\t'),
                _ => {}
            },
            Event::Empty(e) => match e.name().as_ref() {
                "w:tab" => out.push('\t'),
                "w:br" | "w:cr" => out.push('\n'),
                _ => {}
            },
            Event::Text(t) if in_text => {
                if out.len() + t.len() > MAX_EXTRACTED_BYTES { bail!("extracted document exceeds the {MAX_EXTRACTED_BYTES} byte limit"); }
                out.push_str(t.as_ref());
            }
            Event::GeneralRef(r) if in_text => {
                if let Ok(Some(c)) = r.resolve_char_ref() {
                    out.push(c);
                } else {
                    out.push_str(match r.as_ref() {
                        "amp" => "&",
                        "lt" => "<",
                        "gt" => ">",
                        "quot" => "\"",
                        "apos" => "'",
                        _ => "",
                    });
                }
            }
            Event::Eof => break,
            _ => {}
        }
        if out.len() > MAX_EXTRACTED_BYTES { bail!("extracted document exceeds the {MAX_EXTRACTED_BYTES} byte limit"); }
    }
    Ok(out)
}

fn read_xml(reader: impl Read, limit: usize) -> anyhow::Result<String> {
    let mut bytes = Vec::new();
    reader.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit { bail!("DOCX document.xml exceeds the 64 MiB limit"); }
    String::from_utf8(bytes).context("DOCX document.xml is not UTF-8")
}

/// Normalise line endings, drop control characters, collapse runs of blank lines.
fn tidy(s: &str) -> String {
    let s = s.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(s.len());
    let mut blank = 0;
    for line in s.lines() {
        let line: String = line.chars().filter(|c| !c.is_control() || *c == '\t').collect();
        let line = line.trim_end();
        if line.trim().is_empty() {
            blank += 1;
            if blank == 1 && !out.is_empty() {
                out.push('\n');
            }
        } else {
            blank = 0;
            out.push_str(line);
            out.push('\n');
        }
    }
    out.trim().to_string()
}

/// A piece of a document to embed.
#[derive(Debug, Clone, PartialEq)]
pub struct Piece {
    pub page: Option<i32>,
    pub text: String,
}

/// Split pages into chunks of about `target` characters, breaking at paragraph,
/// line, sentence or word boundaries, with `overlap` characters carried over.
pub fn chunk(pages: &[String], target: usize, overlap: usize) -> anyhow::Result<Vec<Piece>> {
    validate_pages(pages)?;
    if target == 0 || overlap >= target { bail!("invalid document chunk size/overlap"); }
    let paged = pages.len() > 1;
    let mut out = Vec::new();
    for (i, page) in pages.iter().enumerate() {
        let chars: Vec<char> = page.chars().collect();
        let mut start = 0;
        while start < chars.len() {
            let hard_end = (start + target).min(chars.len());
            let end = if hard_end == chars.len() { hard_end } else { break_point(&chars, start, hard_end) };
            let text: String = chars[start..end].iter().collect();
            let text = text.trim();
            if !text.is_empty() {
                if out.len() >= MAX_CHUNKS { bail!("document exceeds the {MAX_CHUNKS} chunk limit"); }
                out.push(Piece { page: paged.then_some(i as i32 + 1), text: text.to_string() });
            }
            if end >= chars.len() {
                break;
            }
            // Step back by the overlap, but always move forward; start on a word.
            let mut next = end.saturating_sub(overlap).max(start + 1);
            while next < end && !chars[next - 1].is_whitespace() {
                next += 1;
            }
            start = next;
        }
    }
    Ok(out)
}

/// Best place to cut in `chars[start..end]`, preferring later and stronger boundaries.
fn break_point(chars: &[char], start: usize, end: usize) -> usize {
    let min = start + (end - start) / 2;
    let window = &chars[min..end];
    let find = |pred: &dyn Fn(usize) -> bool| (0..window.len()).rev().find(|&i| pred(i)).map(|i| min + i + 1);
    find(&|i| window[i] == '\n' && i > 0 && window[i - 1] == '\n')
        .or_else(|| find(&|i| window[i] == '\n'))
        .or_else(|| find(&|i| matches!(window[i], '.' | '!' | '?' | '؟' | '。') && window.get(i + 1).is_none_or(|c| c.is_whitespace())))
        .or_else(|| find(&|i| window[i].is_whitespace()))
        .unwrap_or(end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_formats() {
        assert_eq!(detect("a.pdf", "", b"%PDF-1.7").unwrap(), Format::Pdf);
        assert_eq!(detect("x", "text/html", b"\x89PNG\r\n\x1a\n").unwrap(), Format::Image);
        assert_eq!(detect("notes.md", "", b"# Hi").unwrap(), Format::Text);
        assert_eq!(detect("main.rs", "application/octet-stream", b"fn main(){}").unwrap(), Format::Text);
        assert_eq!(detect("page.html", "", b"<html>").unwrap(), Format::Html);
        assert!(detect("blob.bin", "application/octet-stream", &[0, 159, 146, 150]).is_err());
    }

    #[test]
    fn chunks_with_overlap_and_pages() {
        let para = "The quick brown fox jumps over the lazy dog. ".repeat(40);
        let pieces = chunk(&[para.clone(), "Second page.".into()], 300, 50).unwrap();
        assert!(pieces.len() > 3);
        assert!(pieces.iter().all(|p| p.text.chars().count() <= 300));
        assert_eq!(pieces.last().unwrap().page, Some(2));
        assert_eq!(pieces[0].page, Some(1));
        // Single-page documents carry no page numbers.
        assert_eq!(chunk(&["hello".into()], 300, 50).unwrap(), vec![Piece { page: None, text: "hello".into() }]);
    }

    #[test]
    fn chunks_arabic() {
        let t = "مرحبا بالعالم. هذا نص تجريبي للتقسيم. ".repeat(30);
        let pieces = chunk(&[t], 200, 40).unwrap();
        assert!(pieces.len() > 3 && pieces.iter().all(|p| !p.text.is_empty()));
    }

    #[test]
    fn reads_docx() {
        use std::io::Write;
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut z = zip::ZipWriter::new(&mut buf);
            z.start_file("word/document.xml", zip::write::SimpleFileOptions::default()).unwrap();
            z.write_all(br#"<?xml version="1.0"?><w:document xmlns:w="x"><w:body><w:p><w:r><w:t>Hello</w:t></w:r><w:r><w:t xml:space="preserve"> &amp; world</w:t></w:r></w:p><w:p><w:r><w:t>Line two</w:t></w:r></w:p></w:body></w:document>"#).unwrap();
            z.finish().unwrap();
        }
        let pages = extract(Format::Docx, buf.get_ref()).unwrap();
        assert_eq!(pages[0], "Hello & world\nLine two");
    }

    #[test]
    fn rejects_oversized_docx_xml_instead_of_truncating() {
        use std::io::Write;
        assert_eq!(read_xml(&b"1234"[..], 4).unwrap(), "1234");
        assert!(read_xml(&b"12345"[..], 4).unwrap_err().to_string().contains("exceeds"));
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buf);
            zip.start_file("word/document.xml", zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated)).unwrap();
            let block = [b' '; 8192];
            for _ in 0..MAX_DOCX_XML_BYTES / block.len() { zip.write_all(&block).unwrap(); }
            zip.write_all(b"x").unwrap();
            zip.finish().unwrap();
        }
        assert!(extract(Format::Docx, buf.get_ref()).unwrap_err().to_string().contains("64 MiB"));
    }

    #[test]
    fn bounds_extracted_pages_bytes_and_chunks() {
        assert!(validate_pages(&vec![String::new(); MAX_PAGES + 1]).is_err());
        assert!(extract(Format::Text, &vec![b'a'; MAX_EXTRACTED_BYTES + 1]).is_err());
        assert!(chunk(&["a".repeat(MAX_CHUNKS + 1)], 1, 0).unwrap_err().to_string().contains("chunk limit"));
        assert_eq!(chunk(&["a".repeat(MAX_CHUNKS)], 1, 0).unwrap().len(), MAX_CHUNKS);
        assert!(chunk(&["a".into()], 0, 0).is_err());
    }

    #[test]
    fn raster_mime_comes_only_from_magic() {
        assert_eq!(image_mime(b"GIF8<html>executable</html>"), None);
        assert_eq!(image_mime(b"GIF89a<html>ignored MIME</html>"), Some("image/gif"));
        assert_eq!(image_mime(b"\x89PNG\r\n\x1a\n"), Some("image/png"));
        assert_eq!(image_mime(b"\xff\xd8\xff"), Some("image/jpeg"));
        assert_eq!(image_mime(b"RIFFxxxxWEBP"), Some("image/webp"));
        assert_eq!(image_mime(b"<svg xmlns='http://www.w3.org/2000/svg'/ >"), None);
    }
}
