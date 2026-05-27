//! OOXML ZIP container helpers: format detection, part reading, relationships.

use std::collections::HashMap;
use std::io::{Cursor, Read};

use quick_xml::events::Event;
use quick_xml::reader::Reader;
use zip::ZipArchive;

use crate::error::OfficeError;
use crate::scan::local_name;
use crate::types::OfficeFormat;

/// Detect the OOXML flavour by probing for the canonical root part of each
/// format. We avoid parsing `[Content_Types].xml` since the filename probe is
/// faster and authoritative for these three formats.
pub(crate) fn detect_format<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
) -> Result<OfficeFormat, OfficeError> {
    let mut seen_word = false;
    let mut seen_ppt = false;
    let mut seen_xl = false;
    let mut any_xml = false;
    for i in 0..archive.len() {
        let name = archive
            .by_index(i)
            .map_err(OfficeError::from)?
            .name()
            .to_owned();
        if name == "word/document.xml" {
            seen_word = true;
        } else if name == "ppt/presentation.xml" {
            seen_ppt = true;
        } else if name == "xl/workbook.xml" {
            seen_xl = true;
        }
        if name == "[Content_Types].xml" {
            any_xml = true;
        }
    }
    if seen_word {
        return Ok(OfficeFormat::Docx);
    }
    if seen_ppt {
        return Ok(OfficeFormat::Pptx);
    }
    if seen_xl {
        return Ok(OfficeFormat::Xlsx);
    }
    if any_xml {
        Err(OfficeError::UnsupportedFormat)
    } else {
        Err(OfficeError::NotOoxml)
    }
}

/// Read a part by name into memory. Returns `None` if the part is absent.
pub(crate) fn read_part<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
    name: &str,
) -> Result<Option<Vec<u8>>, OfficeError> {
    let mut file = match archive.by_name(name) {
        Ok(f) => f,
        Err(zip::result::ZipError::FileNotFound) => return Ok(None),
        Err(e) => return Err(OfficeError::Zip(e)),
    };
    let mut buf = Vec::with_capacity(file.size() as usize);
    file.read_to_end(&mut buf)?;
    Ok(Some(buf))
}

/// Parse a `_rels/<part>.rels` file into a map: `Id -> Target`.
///
/// Targets are returned as-is (relative). The caller is responsible for
/// resolving them against the directory of the source part.
pub(crate) fn parse_relationships(xml: &[u8]) -> Result<HashMap<String, String>, OfficeError> {
    let mut reader = Reader::from_reader(xml);
    reader.config_mut().trim_text(false);
    let mut map = HashMap::new();
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Empty(e)) | Ok(Event::Start(e))
                if local_name(e.name().as_ref()) == b"Relationship" => {
                    let mut id = None;
                    let mut target = None;
                    for attr in e.attributes().flatten() {
                        match attr.key.as_ref() {
                            b"Id" => id = Some(String::from_utf8_lossy(&attr.value).into_owned()),
                            b"Target" => {
                                target = Some(String::from_utf8_lossy(&attr.value).into_owned());
                            }
                            _ => {}
                        }
                    }
                    if let (Some(id), Some(target)) = (id, target) {
                        map.insert(id, target);
                    }
                }
            Ok(Event::Eof) => break,
            Err(e) => return Err(OfficeError::Xml(e.to_string())),
            _ => {}
        }
        buf.clear();
    }
    Ok(map)
}

/// Resolve a relationship target against the directory of its source part.
///
/// PPTX/XLSX often emit targets like `slides/slide1.xml` or `../media/image1.png`.
/// We normalise relative `..` segments and produce an archive-relative path.
pub(crate) fn resolve_target(source_part: &str, target: &str) -> String {
    if target.starts_with('/') {
        return target.trim_start_matches('/').to_string();
    }
    let parent = match source_part.rfind('/') {
        Some(idx) => &source_part[..idx],
        None => "",
    };
    let mut segments: Vec<&str> = if parent.is_empty() {
        Vec::new()
    } else {
        parent.split('/').collect()
    };
    for seg in target.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other),
        }
    }
    segments.join("/")
}

/// Try to read the document title from `docProps/core.xml`. Returns `None`
/// if the part is absent or has no `<dc:title>` element.
pub(crate) fn read_title<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
) -> Option<String> {
    let bytes = read_part(archive, "docProps/core.xml").ok().flatten()?;
    let mut reader = Reader::from_reader(Cursor::new(&bytes));
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();
    let mut in_title = false;
    let mut title = String::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e))
                if local_name(e.name().as_ref()) == b"title" => {
                    in_title = true;
                }
            Ok(Event::End(e))
                if local_name(e.name().as_ref()) == b"title" => {
                    in_title = false;
                }
            Ok(Event::Text(e)) => {
                if in_title
                    && let Ok(s) = e.decode()
                {
                    title.push_str(s.as_ref());
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    let trimmed = title.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Scan `[Content_Types].xml` for parts with the `application/pdf` content
/// type. Returns absolute part paths (without leading `/`).
pub(crate) fn list_embedded_pdf_parts<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
) -> Vec<String> {
    let Ok(Some(xml)) = read_part(archive, "[Content_Types].xml") else {
        return Vec::new();
    };
    let mut reader = Reader::from_reader(Cursor::new(&xml));
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();
    let mut out = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Empty(e)) | Ok(Event::Start(e))
                if local_name(e.name().as_ref()) == b"Override" => {
                    let mut part = None;
                    let mut ct = None;
                    for attr in e.attributes().flatten() {
                        match attr.key.as_ref() {
                            b"PartName" => {
                                part = Some(String::from_utf8_lossy(&attr.value).into_owned());
                            }
                            b"ContentType" => {
                                ct = Some(String::from_utf8_lossy(&attr.value).into_owned());
                            }
                            _ => {}
                        }
                    }
                    if let (Some(p), Some(c)) = (part, ct)
                        && c == "application/pdf"
                    {
                        out.push(p.trim_start_matches('/').to_string());
                    }
                }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    out
}

/// Distribute `n` 1-indexed positions evenly across `total` units.
/// Always includes the first and last unit. Same algorithm as
/// pdf-inspector::distribute_pages.
pub(crate) fn distribute_units(n: u32, total: u32) -> Vec<u32> {
    if n == 0 || total == 0 {
        return Vec::new();
    }
    if n >= total {
        return (1..=total).collect();
    }
    let mut indices = Vec::with_capacity(n as usize);
    indices.push(1);
    if n > 1 {
        indices.push(total);
    }
    let remaining = n.saturating_sub(2);
    if remaining > 0 && total > 2 {
        let step = (total - 2) / (remaining + 1);
        if step > 0 {
            for i in 1..=remaining {
                let idx = 1 + (step * i);
                if idx > 1 && idx < total && !indices.contains(&idx) {
                    indices.push(idx);
                }
            }
        }
    }
    indices.sort();
    indices.dedup();
    indices
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_handles_dotdot() {
        // Relationships resolve against the *source part*, not the .rels file.
        assert_eq!(
            resolve_target("ppt/slides/slide1.xml", "../media/image1.png"),
            "ppt/media/image1.png"
        );
        assert_eq!(
            resolve_target("xl/workbook.xml", "worksheets/sheet1.xml"),
            "xl/worksheets/sheet1.xml"
        );
        assert_eq!(resolve_target("anywhere", "/abs/path.xml"), "abs/path.xml");
    }

    #[test]
    fn distribute_picks_endpoints() {
        let s = distribute_units(8, 50);
        // First and last always present.
        assert_eq!(*s.first().unwrap(), 1);
        assert_eq!(*s.last().unwrap(), 50);
        // 8 evenly-spaced positions across 50 (≤ 8 entries, no dup).
        assert!(s.len() <= 8);
        assert_eq!(distribute_units(3, 5), vec![1, 2, 5]);
        // n >= total returns 1..=total.
        assert_eq!(distribute_units(10, 4), vec![1, 2, 3, 4]);
        assert_eq!(distribute_units(0, 10), Vec::<u32>::new());
    }
}
