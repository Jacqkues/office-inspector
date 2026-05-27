//! Xlsx-specific detection: sheet enumeration + per-sheet signal scan.
//!
//! Spreadsheets have no fixed visual area, so image-dominance heuristics
//! don't apply directly. We instead rely on the simpler signal "sheet has
//! drawing or OLE refs but zero cells" → needs OCR.

use std::io::{Cursor, Read, Seek};

use quick_xml::events::{BytesStart, Event};
use quick_xml::reader::Reader;
use zip::ZipArchive;

use crate::error::OfficeError;
use crate::ooxml::{parse_relationships, read_part, resolve_target};
use crate::scan::{ScanVocab, UnitAnalysis, local_name, scan_part};
use crate::types::DetectionConfig;

use super::UnitHandle;

pub(crate) fn list_units<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
) -> Result<Vec<UnitHandle>, OfficeError> {
    let workbook_bytes = read_part(archive, "xl/workbook.xml")?
        .ok_or_else(|| OfficeError::Malformed("missing xl/workbook.xml".into()))?;
    let rels_bytes = read_part(archive, "xl/_rels/workbook.xml.rels")?.unwrap_or_default();
    let rels = if rels_bytes.is_empty() {
        std::collections::HashMap::new()
    } else {
        parse_relationships(&rels_bytes)?
    };

    let sheets = read_sheet_entries(&workbook_bytes);
    let mut units = Vec::with_capacity(sheets.len());
    for (idx, (name, rid)) in sheets.into_iter().enumerate() {
        let part = match rels.get(&rid) {
            Some(t) => resolve_target("xl/workbook.xml", t),
            None => continue,
        };
        units.push(UnitHandle::Sheet {
            number: (idx + 1) as u32,
            name,
            part,
        });
    }
    Ok(units)
}

pub(crate) fn scan_unit<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    handle: &UnitHandle,
    config: &DetectionConfig,
) -> Result<UnitAnalysis, OfficeError> {
    let part = match handle {
        UnitHandle::Sheet { part, .. } => part.clone(),
        _ => return Err(OfficeError::Malformed("expected Sheet handle".into())),
    };
    let xml = read_part(archive, &part)?
        .ok_or_else(|| OfficeError::Malformed(format!("missing sheet part {part}")))?;

    let vocab = ScanVocab {
        // In a worksheet, the text-bearing content is a `<v>` element inside a
        // `<c>` cell. Inline strings appear under `<is><t>`. Counting `<v>`
        // gives a clean per-cell signal, and counting `<t>` catches the inline
        // strings. They never co-occur on the same cell.
        text_local: &[b"v", b"t"],
        // Drawings live in separate parts referenced through sheet rels —
        // image_count is computed below via the rels walk, not here.
        image_scope_local: &[],
        ext_local: &[],
        ole_local: &[b"oleObject"],
        ink_local: &[b"contentPart", b"inkLst"],
        // Worksheets don't have rPr-style formatting runs at the sheet level
        // (styling lives in styles.xml referenced by cell `s=` attribute).
        // We leave font_changes at 0 — newspaper override doesn't apply to xlsx.
        font_change_local: &[],
        section_break_local: &[],
        unit_area_emu_sq: 0,
        image_dominance_threshold: config.image_dominance_threshold,
    };
    let mut analysis = scan_part(&xml, &vocab, false)
        .units
        .into_iter()
        .next()
        .unwrap_or_default();

    // Walk sheet rels for drawings and oleObjects. Each drawing part can
    // contain multiple `<xdr:pic>` elements.
    let rel_part = sheet_rels_path(&part);
    if let Ok(Some(rels_bytes)) = read_part(archive, &rel_part) {
        let rels = parse_relationships(&rels_bytes).unwrap_or_default();
        for target in rels.values() {
            let resolved = resolve_target(&part, target);
            // Drawing parts: count `<xdr:pic>` elements as images. Each
            // drawing typically holds a handful of pictures.
            if resolved.contains("/drawings/") {
                if let Ok(Some(d)) = read_part(archive, &resolved) {
                    analysis.image_count = analysis
                        .image_count
                        .saturating_add(count_pics_in_drawing(&d));
                }
            } else if resolved.contains("/embeddings/") {
                // OLE-embedded objects (charts, oleObject*.bin). Surface as
                // ole_count so the classifier treats this sheet as Mixed when
                // there's no cell text.
                analysis.ole_count = analysis.ole_count.saturating_add(1);
            }
        }
    }

    Ok(analysis)
}

fn sheet_rels_path(sheet_part: &str) -> String {
    let (dir, file) = match sheet_part.rfind('/') {
        Some(idx) => (&sheet_part[..idx], &sheet_part[idx + 1..]),
        None => ("", sheet_part),
    };
    format!("{dir}/_rels/{file}.rels")
}

/// Read `<sheet name="…" r:id="…"/>` entries from workbook.xml in order.
fn read_sheet_entries(xml: &[u8]) -> Vec<(String, String)> {
    let mut reader = Reader::from_reader(Cursor::new(xml));
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();
    let mut out = Vec::new();
    let mut in_sheets = false;
    loop {
        let ev = match reader.read_event_into(&mut buf) {
            Ok(e) => e,
            Err(_) => break,
        };
        match ev {
            Event::Start(e) => {
                if local_name(e.name().as_ref()) == b"sheets" {
                    in_sheets = true;
                } else if in_sheets
                    && local_name(e.name().as_ref()) == b"sheet"
                    && let Some(entry) = extract_sheet(&e)
                {
                    out.push(entry);
                }
            }
            Event::Empty(e) => {
                if in_sheets
                    && local_name(e.name().as_ref()) == b"sheet"
                    && let Some(entry) = extract_sheet(&e)
                {
                    out.push(entry);
                }
            }
            Event::End(e)
                if local_name(e.name().as_ref()) == b"sheets" => {
                    in_sheets = false;
                }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }
    out
}

fn extract_sheet(e: &BytesStart<'_>) -> Option<(String, String)> {
    let mut name = None;
    let mut rid = None;
    for attr in e.attributes().flatten() {
        match attr.key.as_ref() {
            b"name" => {
                name = std::str::from_utf8(&attr.value).ok().map(str::to_owned);
            }
            b"r:id" => {
                rid = std::str::from_utf8(&attr.value).ok().map(str::to_owned);
            }
            _ => {}
        }
    }
    match (name, rid) {
        (Some(n), Some(r)) => Some((n, r)),
        _ => None,
    }
}

fn count_pics_in_drawing(xml: &[u8]) -> u32 {
    let mut reader = Reader::from_reader(Cursor::new(xml));
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();
    let mut count = 0u32;
    loop {
        let ev = match reader.read_event_into(&mut buf) {
            Ok(e) => e,
            Err(_) => break,
        };
        match ev {
            Event::Start(e) | Event::Empty(e)
                if local_name(e.name().as_ref()) == b"pic" => {
                    count = count.saturating_add(1);
                }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }
    count
}
