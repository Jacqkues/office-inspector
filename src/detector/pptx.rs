//! Pptx-specific detection: slide enumeration and per-slide signal scan.

use std::io::{Cursor, Read, Seek};

use quick_xml::events::{BytesStart, Event};
use quick_xml::reader::Reader;
use zip::ZipArchive;

use crate::error::OfficeError;
use crate::ooxml::{parse_relationships, read_part, resolve_target};
use crate::scan::{ScanVocab, UnitAnalysis, attr_u64, local_name, scan_part};
use crate::types::DetectionConfig;

use super::UnitHandle;

/// Default 16:9 widescreen slide size in EMU. Used when `<p:sldSz>` is absent.
const DEFAULT_SLIDE_CX: u128 = 12192000;
const DEFAULT_SLIDE_CY: u128 = 6858000;

/// Enumerate slides in presentation order.
pub(crate) fn list_units<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
) -> Result<Vec<UnitHandle>, OfficeError> {
    let rels_bytes = read_part(archive, "ppt/_rels/presentation.xml.rels")?
        .ok_or_else(|| OfficeError::Malformed("missing ppt/_rels/presentation.xml.rels".into()))?;
    let rels = parse_relationships(&rels_bytes)?;
    let presentation = read_part(archive, "ppt/presentation.xml")?
        .ok_or_else(|| OfficeError::Malformed("missing ppt/presentation.xml".into()))?;

    // Walk presentation.xml for the <p:sldIdLst> order. Each <p:sldId r:id="…"/>
    // entry resolves through the rels map to a slide part path.
    let ordered_rids = read_slide_rids(&presentation);

    let mut units = Vec::with_capacity(ordered_rids.len());
    for (idx, rid) in ordered_rids.iter().enumerate() {
        if let Some(target) = rels.get(rid) {
            let part = resolve_target("ppt/presentation.xml", target);
            units.push(UnitHandle::Slide {
                number: (idx + 1) as u32,
                part,
            });
        }
    }

    // Fallback: decks where sldIdLst is unparseable or empty. Enumerate
    // ppt/slides/slide*.xml in numeric-suffix order.
    if units.is_empty() {
        let mut names: Vec<String> = (0..archive.len())
            .filter_map(|i| archive.by_index(i).ok().map(|f| f.name().to_owned()))
            .filter(|n| n.starts_with("ppt/slides/slide") && n.ends_with(".xml"))
            .collect();
        names.sort_by_key(|n| slide_number_from_filename(n).unwrap_or(u32::MAX));
        for (idx, part) in names.into_iter().enumerate() {
            units.push(UnitHandle::Slide {
                number: (idx + 1) as u32,
                part,
            });
        }
    }
    Ok(units)
}

pub(crate) fn scan_unit<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    handle: &UnitHandle,
    config: &DetectionConfig,
) -> Result<UnitAnalysis, OfficeError> {
    let part = match handle {
        UnitHandle::Slide { part, .. } => part.as_str(),
        _ => return Err(OfficeError::Malformed("expected Slide handle".into())),
    };
    let xml = read_part(archive, part)?
        .ok_or_else(|| OfficeError::Malformed(format!("missing slide part {part}")))?;

    let slide_area = slide_area_emu_sq(archive);
    let vocab = ScanVocab {
        // DrawingML text run is `<a:t>`.
        text_local: &[b"t"],
        // Image scope: `<p:pic>` and the rarer `<pic:pic>`. We only count
        // `<a:ext>` as an image extent inside one of these.
        image_scope_local: &[b"pic"],
        ext_local: &[b"ext"],
        ole_local: &[b"oleObj", b"OLEObject"],
        ink_local: &[b"inkLst", b"contentPart"],
        font_change_local: &[b"rPr"],
        section_break_local: &[],
        unit_area_emu_sq: slide_area,
        image_dominance_threshold: config.image_dominance_threshold,
    };
    let out = scan_part(&xml, &vocab, false);
    Ok(out.units.into_iter().next().unwrap_or_default())
}

/// Walk presentation.xml events and collect rIds from `<p:sldId r:id="…"/>`
/// in order.
fn read_slide_rids(xml: &[u8]) -> Vec<String> {
    let mut reader = Reader::from_reader(Cursor::new(xml));
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();
    let mut out = Vec::new();
    let mut in_sld_id_lst = false;
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                if local_name(e.name().as_ref()) == b"sldIdLst" {
                    in_sld_id_lst = true;
                } else if in_sld_id_lst
                    && local_name(e.name().as_ref()) == b"sldId"
                    && let Some(rid) = extract_rid(&e)
                {
                    out.push(rid);
                }
            }
            Ok(Event::Empty(e)) => {
                if in_sld_id_lst
                    && local_name(e.name().as_ref()) == b"sldId"
                    && let Some(rid) = extract_rid(&e)
                {
                    out.push(rid);
                }
            }
            Ok(Event::End(e))
                if local_name(e.name().as_ref()) == b"sldIdLst" => {
                    in_sld_id_lst = false;
                }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    out
}

fn extract_rid(e: &BytesStart<'_>) -> Option<String> {
    for attr in e.attributes().flatten() {
        // `r:id` is the standard form, but some files use no-prefix `id` for
        // the rel-id when the namespace context is unambiguous. Match either
        // by local-name `id` only when the key is exactly `r:id`.
        if attr.key.as_ref() == b"r:id" {
            return std::str::from_utf8(&attr.value).ok().map(str::to_owned);
        }
    }
    None
}

fn slide_number_from_filename(name: &str) -> Option<u32> {
    let stem = name.strip_prefix("ppt/slides/slide")?;
    let num = stem.strip_suffix(".xml")?;
    num.parse().ok()
}

/// Read `<p:sldSz cx cy>` and return `cx * cy` in EMU². Used as the
/// dominance reference for image-template detection.
fn slide_area_emu_sq<R: Read + Seek>(archive: &mut ZipArchive<R>) -> u128 {
    let bytes = match read_part(archive, "ppt/presentation.xml") {
        Ok(Some(b)) => b,
        _ => return DEFAULT_SLIDE_CX.saturating_mul(DEFAULT_SLIDE_CY),
    };
    let mut reader = Reader::from_reader(Cursor::new(&bytes));
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();
    loop {
        let ev = match reader.read_event_into(&mut buf) {
            Ok(e) => e,
            Err(_) => break,
        };
        match ev {
            Event::Empty(e) | Event::Start(e)
                if local_name(e.name().as_ref()) == b"sldSz" => {
                    let cx = attr_u64(&e, b"cx").unwrap_or(DEFAULT_SLIDE_CX as u64) as u128;
                    let cy = attr_u64(&e, b"cy").unwrap_or(DEFAULT_SLIDE_CY as u64) as u128;
                    return cx.saturating_mul(cy);
                }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }
    DEFAULT_SLIDE_CX.saturating_mul(DEFAULT_SLIDE_CY)
}
