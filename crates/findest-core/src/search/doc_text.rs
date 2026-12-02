//! The text inside documents, for `content:`: Office and OpenDocument files
//! (zipped XML), iWork files (zipped, Snappy-compressed protobuf, whose text
//! is plain UTF-8 once decompressed) and PDFs (through PDFKit on macOS).

use std::path::Path;

/// Uncompressed bytes taken from one document at most (guards against zip bombs).
const MAX_EXPANDED: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Word,
    Excel,
    PowerPoint,
    OpenDocument,
    IWork,
    Pdf,
}

/// The kind of document a (lowercase) extension names, if it's one whose text is extracted.
pub(crate) fn kind(ext: &str) -> Option<Kind> {
    Some(match ext {
        "docx" | "docm" | "dotx" => Kind::Word,
        "xlsx" | "xlsm" => Kind::Excel,
        "pptx" | "pptm" | "ppsx" => Kind::PowerPoint,
        "odt" | "ods" | "odp" => Kind::OpenDocument,
        "pages" | "key" | "numbers" => Kind::IWork,
        "pdf" => Kind::Pdf,
        _ => return None,
    })
}

/// The document's text (for iWork, its decompressed records, text included),
/// or `None` if it couldn't be read. `bytes` is the file's contents (not
/// needed for PDFs, which PDFKit reads itself).
pub(crate) fn text(path: &Path, kind: Kind, bytes: &[u8]) -> Option<Vec<u8>> {
    if kind == Kind::Pdf {
        return pdf_text(path);
    }
    let entries = zip_entries(bytes)?;
    let wanted = |name: &str| match kind {
        Kind::Word => {
            name.starts_with("word/")
                && name.ends_with(".xml")
                && ["document", "header", "footer", "footnotes", "endnotes", "comments"].iter().any(|p| name[5..].starts_with(p))
        }
        Kind::Excel => name == "xl/sharedStrings.xml" || (name.starts_with("xl/worksheets/") && name.ends_with(".xml")),
        Kind::PowerPoint => {
            (name.starts_with("ppt/slides/") || name.starts_with("ppt/notesSlides/")) && name.ends_with(".xml")
        }
        Kind::OpenDocument => name == "content.xml",
        Kind::IWork => name.ends_with(".iwa"),
        Kind::Pdf => false,
    };
    let mut out = Vec::new();
    for entry in entries.iter().filter(|e| wanted(&e.name)) {
        let data = zip_read(bytes, entry, MAX_EXPANDED.saturating_sub(out.len()))?;
        if kind == Kind::IWork {
            iwa_decode(&data, &mut out)?;
        } else {
            xml_text(&data, &mut out);
        }
        out.push(b'\n');
        if out.len() >= MAX_EXPANDED {
            break;
        }
    }
    Some(out)
}

// ---- Zip ---------------------------------------------------------------

struct ZipEntry {
    name: String,
    method: u16,
    size: usize,
    offset: usize,
}

fn u16_at(b: &[u8], i: usize) -> Option<usize> {
    Some(u16::from_le_bytes(b.get(i..i + 2)?.try_into().ok()?) as usize)
}

fn u32_at(b: &[u8], i: usize) -> Option<usize> {
    Some(u32::from_le_bytes(b.get(i..i + 4)?.try_into().ok()?) as usize)
}

/// The entries of a zip archive, from its central directory.
fn zip_entries(b: &[u8]) -> Option<Vec<ZipEntry>> {
    // The end record is last, after a comment of up to 64 KB.
    let floor = b.len().saturating_sub(22 + 65_535);
    let end = (floor..=b.len().checked_sub(22)?).rev().find(|&i| b[i..].starts_with(b"PK\x05\x06"))?;
    let count = u16_at(b, end + 10)?;
    let mut at = u32_at(b, end + 16)?;
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        if !b.get(at..)?.starts_with(b"PK\x01\x02") {
            return None;
        }
        let name_len = u16_at(b, at + 28)?;
        entries.push(ZipEntry {
            name: String::from_utf8_lossy(b.get(at + 46..at + 46 + name_len)?).into_owned(),
            method: u16_at(b, at + 10)? as u16,
            size: u32_at(b, at + 20)?,
            offset: u32_at(b, at + 42)?,
        });
        at += 46 + name_len + u16_at(b, at + 30)? + u16_at(b, at + 32)?;
    }
    Some(entries)
}

/// An entry's contents, uncompressed (at most `limit` bytes).
fn zip_read(b: &[u8], entry: &ZipEntry, limit: usize) -> Option<Vec<u8>> {
    let local = entry.offset;
    if !b.get(local..)?.starts_with(b"PK\x03\x04") {
        return None;
    }
    let start = local + 30 + u16_at(b, local + 26)? + u16_at(b, local + 28)?;
    let data = b.get(start..start.checked_add(entry.size)?)?;
    match entry.method {
        0 => Some(data[..data.len().min(limit)].to_vec()),
        8 => match miniz_oxide::inflate::decompress_to_vec_with_limit(data, limit) {
            Ok(out) => Some(out),
            // Over the limit: keep what fits.
            Err(e) if e.status == miniz_oxide::inflate::TINFLStatus::HasMoreOutput => Some(e.output),
            Err(_) => None,
        },
        _ => None,
    }
}

// ---- XML ---------------------------------------------------------------

/// Appends the text of an XML document: tags dropped, entities decoded, and a
/// line break after each paragraph, row or cell so words don't run together.
fn xml_text(xml: &[u8], out: &mut Vec<u8>) {
    let mut i = 0;
    while i < xml.len() {
        match xml[i] {
            b'<' => {
                let end = memchr::memchr(b'>', &xml[i..]).map_or(xml.len(), |e| i + e);
                let tag = &xml[i + 1..end];
                // `</w:p>`, `</a:p>`, `</text:p>`, `<w:br/>`, `</si>`, `</c>`, …
                let name = tag.strip_prefix(b"/").unwrap_or(tag);
                let name = name.split(|&c| c == b' ' || c == b'/').next().unwrap_or(name);
                let local = name.rsplit(|&c| c == b':').next().unwrap_or(name);
                if matches!(local, b"p" | b"br" | b"tab" | b"si" | b"c" | b"h" | b"cr" | b"table-cell" | b"line-break") {
                    out.push(b'\n');
                }
                i = end + 1;
            }
            b'&' => {
                let end = xml[i..].iter().take(12).position(|&c| c == b';').map(|e| i + e);
                let decoded = end.and_then(|end| entity(&xml[i + 1..end]).map(|c| (c, end)));
                match decoded {
                    Some((c, end)) => {
                        let mut buf = [0u8; 4];
                        out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                        i = end + 1;
                    }
                    None => {
                        out.push(b'&');
                        i += 1;
                    }
                }
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
}

fn entity(name: &[u8]) -> Option<char> {
    match name {
        b"amp" => Some('&'),
        b"lt" => Some('<'),
        b"gt" => Some('>'),
        b"quot" => Some('"'),
        b"apos" => Some('\''),
        [b'#', b'x' | b'X', hex @ ..] => char::from_u32(u32::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?),
        [b'#', dec @ ..] => char::from_u32(std::str::from_utf8(dec).ok()?.parse().ok()?),
        _ => None,
    }
}

// ---- iWork (.iwa) --------------------------------------------------------

/// Appends the decompressed contents of an `.iwa` file: chunks of a 4-byte
/// header (type 0, then a 3-byte little-endian length) and Snappy data.
fn iwa_decode(b: &[u8], out: &mut Vec<u8>) -> Option<()> {
    let mut i = 0;
    while i < b.len() {
        let len = b.get(i + 1..i + 4).map(|l| l[0] as usize | (l[1] as usize) << 8 | (l[2] as usize) << 16)?;
        if b[i] != 0 {
            return None;
        }
        snappy_decode(b.get(i + 4..i + 4 + len)?, out)?;
        i += 4 + len;
    }
    Some(())
}

/// Appends one raw Snappy block, decompressed.
fn snappy_decode(b: &[u8], out: &mut Vec<u8>) -> Option<()> {
    // Uncompressed length (a varint), only used to reserve space.
    let mut i = 0;
    let mut expected = 0usize;
    for shift in (0..35).step_by(7) {
        let byte = *b.get(i)?;
        i += 1;
        expected |= ((byte & 0x7f) as usize) << shift;
        if byte & 0x80 == 0 {
            break;
        }
    }
    let base = out.len();
    out.reserve(expected.min(MAX_EXPANDED));
    while i < b.len() {
        let tag = b[i];
        i += 1;
        let (len, offset) = match tag & 3 {
            0 => {
                let mut len = (tag >> 2) as usize + 1;
                if len > 60 {
                    let extra = len - 60;
                    len = (0..extra).try_fold(0usize, |acc, k| Some(acc | (*b.get(i + k)? as usize) << (8 * k)))? + 1;
                    i += extra;
                }
                out.extend_from_slice(b.get(i..i.checked_add(len)?)?);
                i += len;
                continue;
            }
            1 => {
                let offset = ((tag as usize >> 5) << 8) | *b.get(i)? as usize;
                i += 1;
                (4 + ((tag >> 2) & 7) as usize, offset)
            }
            2 => {
                let offset = u16_at(b, i)?;
                i += 2;
                ((tag >> 2) as usize + 1, offset)
            }
            _ => {
                let offset = u32_at(b, i)?;
                i += 4;
                ((tag >> 2) as usize + 1, offset)
            }
        };
        // Copies may overlap what they produce, so go byte by byte.
        if offset == 0 || offset > out.len() - base {
            return None;
        }
        let from = out.len() - offset;
        for k in 0..len {
            out.push(out[from + k]);
        }
        if out.len() > MAX_EXPANDED {
            return None;
        }
    }
    Some(())
}

// ---- PDF ---------------------------------------------------------------

#[cfg(target_os = "macos")]
fn pdf_text(path: &Path) -> Option<Vec<u8>> {
    use objc2::AllocAnyThread;
    use objc2_foundation::{NSString, NSURL};
    use objc2_pdf_kit::PDFDocument;
    objc2::rc::autoreleasepool(|_| unsafe {
        let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
        let doc = PDFDocument::initWithURL(PDFDocument::alloc(), &url)?;
        if doc.isLocked() {
            return None;
        }
        Some(doc.string()?.to_string().into_bytes())
    })
}

#[cfg(not(target_os = "macos"))]
fn pdf_text(_path: &Path) -> Option<Vec<u8>> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A zip with the given entries, the first stored and the rest deflated.
    fn zip(files: &[(&str, &[u8])]) -> Vec<u8> {
        let (mut out, mut central) = (Vec::new(), Vec::new());
        for (n, (name, data)) in files.iter().enumerate() {
            let (method, body) = if n == 0 { (0u16, data.to_vec()) } else { (8, miniz_oxide::deflate::compress_to_vec(data, 6)) };
            let offset = out.len() as u32;
            out.extend_from_slice(b"PK\x03\x04");
            out.extend_from_slice(&[20, 0, 0, 0]);
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&[0; 8]); // time, date, crc
            out.extend_from_slice(&(body.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&[0, 0]);
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&body);
            central.extend_from_slice(b"PK\x01\x02");
            central.extend_from_slice(&[20, 0, 20, 0, 0, 0]);
            central.extend_from_slice(&method.to_le_bytes());
            central.extend_from_slice(&[0; 8]);
            central.extend_from_slice(&(body.len() as u32).to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name.len() as u16).to_le_bytes());
            central.extend_from_slice(&[0; 12]); // extra, comment, disk, attributes
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name.as_bytes());
        }
        let cd_offset = out.len() as u32;
        out.extend_from_slice(&central);
        out.extend_from_slice(b"PK\x05\x06");
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(central.len() as u32).to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&[0, 0]);
        out
    }

    fn text_of(kind: Kind, files: &[(&str, &[u8])]) -> String {
        String::from_utf8(text(Path::new("x"), kind, &zip(files)).unwrap()).unwrap()
    }

    #[test]
    fn word_document() {
        let body = br#"<w:document><w:body><w:p><w:r><w:t>Quarterly </w:t></w:r><w:r><w:t>report</w:t></w:r></w:p><w:p><w:r><w:t>Tom &amp; Jerry &#233;t&#xE9;</w:t></w:r></w:p></w:body></w:document>"#;
        let text = text_of(Kind::Word, &[("[Content_Types].xml", b"<Types/>"), ("word/document.xml", body), ("word/styles.xml", b"<w:styles>NOPE</w:styles>")]);
        assert!(text.contains("Quarterly report"), "runs join: {text:?}");
        assert!(text.contains("Tom & Jerry été"), "entities: {text:?}");
        assert!(!text.contains("reportTom"), "paragraphs don't run together");
        assert!(!text.contains("NOPE"), "styles aren't text");
    }

    #[test]
    fn spreadsheet_and_slides() {
        let strings = b"<sst><si><t>Revenue</t></si><si><t>Costs</t></si></sst>";
        let text = text_of(Kind::Excel, &[("xl/sharedStrings.xml", strings), ("xl/worksheets/sheet1.xml", b"<c><v>1234</v></c>")]);
        assert!(text.contains("Revenue") && text.contains("Costs") && text.contains("1234"));
        let slide = b"<p:sld><a:p><a:r><a:t>Roadmap 2025</a:t></a:r></a:p></p:sld>";
        assert!(text_of(Kind::PowerPoint, &[("ppt/slides/slide1.xml", slide)]).contains("Roadmap 2025"));
    }

    #[test]
    fn snappy_and_iwa() {
        // "abcabcabcX": literal "abc", copy 6 bytes from 3 back, literal "X".
        let block = [10, 2 << 2, b'a', b'b', b'c', (2 << 2) | 1, 3, 0, b'X'];
        let mut out = Vec::new();
        snappy_decode(&block, &mut out).unwrap();
        assert_eq!(out, b"abcabcabcX");
        let mut iwa = vec![0, block.len() as u8, 0, 0];
        iwa.extend_from_slice(&block);
        assert!(text_of(Kind::IWork, &[("Index/Document.iwa", &iwa)]).contains("abcabcabcX"));
        assert!(snappy_decode(&[5, (2 << 2) | 1, 9], &mut Vec::new()).is_none(), "copy from before the start");
    }

    #[test]
    fn not_a_zip() {
        assert!(text(Path::new("x"), Kind::Word, b"plain text, not a zip").is_none());
        assert_eq!(kind("key"), Some(Kind::IWork));
        assert_eq!(kind("txt"), None);
    }
}
