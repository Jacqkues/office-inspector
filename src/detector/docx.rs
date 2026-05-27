//! Docx-specific detection: section enumeration via `<w:sectPr>`.
//!
//! Word doesn't expose explicit pages until layout, so we use `<w:sectPr>`
//! boundaries as our unit. Documents typically have 1–3 sections; section
//! splits often correspond to chapter or layout changes.
//!
//! We deliberately do NOT scan header/footer parts: in practice they hold
//! page-wide logos and footers, not content the caller cares about. Surfacing
//! them as "this doc has images" produces too many false positives. If you
//! need that signal, walk `word/_rels/document.xml.rels` yourself.

use std::io::{Cursor, Read, Seek};

use quick_xml::events::{BytesStart, Event};
use quick_xml::reader::Reader;
use zip::ZipArchive;

use crate::error::OfficeError;
use crate::ooxml::{parse_relationships, read_part, resolve_target};
use crate::scan::{ScanVocab, UnitAnalysis, attr_u64, local_name, scan_part};
use crate::types::{DetectionConfig, OcrUnit};

use super::UnitHandle;

const DOCUMENT_PART: &str = "word/document.xml";
const DOCUMENT_RELS: &str = "word/_rels/document.xml.rels";

/// US Letter reference page area (EMU²). Used for image-dominance ratio when
/// the docx doesn't expose explicit page size.
const DOCX_PAGE_AREA_EMU_SQ: u128 = 7_772_400u128 * 10_058_400u128;

/// Pre-scan document.xml once to discover the section layout.
pub(crate) fn list_units<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
) -> Result<Vec<UnitHandle>, OfficeError> {
    let xml = read_part(archive, DOCUMENT_PART)?
        .ok_or_else(|| OfficeError::Malformed("missing word/document.xml".into()))?;
    let vocab = section_aware_vocab(&DetectionConfig::default());
    let out = scan_part(&xml, &vocab, true);
    let section_count = out.units.len().max(1) as u32;
    Ok((1..=section_count)
        .map(|number| UnitHandle::Section { number })
        .collect())
}

pub(crate) fn scan_unit<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    handle: &UnitHandle,
    config: &DetectionConfig,
) -> Result<UnitAnalysis, OfficeError> {
    let number = match handle {
        UnitHandle::Section { number } => *number,
        _ => return Err(OfficeError::Malformed("expected Section handle".into())),
    };
    let xml = read_part(archive, DOCUMENT_PART)?
        .ok_or_else(|| OfficeError::Malformed("missing word/document.xml".into()))?;
    let vocab = section_aware_vocab(config);
    let out = scan_part(&xml, &vocab, true);
    Ok(out
        .units
        .into_iter()
        .nth((number - 1) as usize)
        .unwrap_or_default())
}

/// Walk `word/document.xml` and collect a per-image OCR-unit for every image
/// whose extent exceeds `config.significant_image_threshold`.
///
/// For each significant image we capture:
/// - the media path inside the archive (`word/media/imageN.png`)
/// - the 1-indexed paragraph the image follows (counted from `<w:p>` starts)
/// - the 1-indexed `<w:lastRenderedPageBreak/>` count + 1 *when* Word saved
///   one; `None` when the doc has none (Pages export, Google Docs, etc.).
///
/// Returns an empty `Vec` when there are no significant images. Resolves
/// `r:embed="rIdN"` through `word/_rels/document.xml.rels` to get the media
/// path; images whose embed id can't be resolved are skipped.
pub(crate) fn collect_significant_images<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    config: &DetectionConfig,
) -> Result<Vec<OcrUnit>, OfficeError> {
    let Some(doc_xml) = read_part(archive, DOCUMENT_PART)? else {
        return Ok(Vec::new());
    };

    // Resolve rId → media path via the document rels. Missing rels file is
    // not fatal: we can still detect drawings but won't know their media path,
    // in which case we fall back to listing `rIdN` as the media identifier.
    let rid_to_media = match read_part(archive, DOCUMENT_RELS)? {
        Some(bytes) => parse_relationships(&bytes)?
            .into_iter()
            .map(|(rid, target)| (rid, resolve_target(DOCUMENT_PART, &target)))
            .collect(),
        None => std::collections::HashMap::new(),
    };

    let mut reader = Reader::from_reader(Cursor::new(&doc_xml));
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();
    let mut out = Vec::new();

    // State machine: count paragraphs and Word's saved page-breaks; while
    // inside a `<w:drawing>`, watch for the extent and the blip's embed id;
    // emit on `</w:drawing>` when extent met the significance threshold.
    let mut paragraph_index: u32 = 0;
    let mut page_break_count: u32 = 0;
    let mut docx_has_layout_hints = false;
    let mut in_drawing = false;
    let mut current_significant = false;
    let mut current_rid: Option<String> = None;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match local_name(e.name().as_ref()) {
                b"p" => paragraph_index = paragraph_index.saturating_add(1),
                b"drawing" => {
                    in_drawing = true;
                    current_significant = false;
                    current_rid = None;
                }
                b"blip" if in_drawing => {
                    current_rid = embed_attr(&e);
                }
                _ => {}
            },
            Ok(Event::Empty(e)) => match local_name(e.name().as_ref()) {
                b"lastRenderedPageBreak" => {
                    page_break_count = page_break_count.saturating_add(1);
                    docx_has_layout_hints = true;
                }
                b"extent" if in_drawing => {
                    let cx = attr_u64(&e, b"cx").unwrap_or(0) as u128;
                    let cy = attr_u64(&e, b"cy").unwrap_or(0) as u128;
                    if cx > 0 && cy > 0 {
                        let area = cx.saturating_mul(cy);
                        let dominance = (area as f64 / DOCX_PAGE_AREA_EMU_SQ as f64) as f32;
                        if dominance >= config.significant_image_threshold {
                            current_significant = true;
                        }
                    }
                }
                b"blip" if in_drawing => {
                    current_rid = embed_attr(&e);
                }
                _ => {}
            },
            Ok(Event::End(e)) => {
                if local_name(e.name().as_ref()) == b"drawing" && in_drawing {
                    if current_significant {
                        let media = match current_rid.as_deref() {
                            Some(rid) => rid_to_media
                                .get(rid)
                                .cloned()
                                .unwrap_or_else(|| format!("rid:{rid}")),
                            None => "unknown".to_string(),
                        };
                        // page_hint: Word writes a `<w:lastRenderedPageBreak/>`
                        // *before* the content that starts on page 2, 3, …
                        // So the image sits on page `count + 1` once any
                        // breaks have been seen. When the doc has no layout
                        // hints at all, we return `None` — it's honest.
                        let page_hint = if docx_has_layout_hints {
                            Some(page_break_count.saturating_add(1))
                        } else {
                            None
                        };
                        out.push(OcrUnit::DocxImage {
                            media,
                            after_paragraph: paragraph_index,
                            page_hint,
                        });
                    }
                    in_drawing = false;
                    current_significant = false;
                    current_rid = None;
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    Ok(out)
}

fn embed_attr(e: &BytesStart<'_>) -> Option<String> {
    for attr in e.attributes().flatten() {
        // r:embed and r:link both point at an image relationship. We accept
        // either — link is rarer but produced by some exporters.
        if attr.key.as_ref() == b"r:embed" || attr.key.as_ref() == b"r:link" {
            return std::str::from_utf8(&attr.value).ok().map(str::to_owned);
        }
    }
    None
}

fn section_aware_vocab(config: &DetectionConfig) -> ScanVocab {
    ScanVocab {
        // WordprocessingML text run is `<w:t>`. Tables also funnel through it.
        text_local: &[b"t"],
        // `<w:drawing>` wraps both inline (`<wp:inline>`) and floated
        // (`<wp:anchor>`) images. We treat the whole `<w:drawing>` block as
        // an image scope and count one `<wp:extent>` inside it.
        image_scope_local: &[b"drawing"],
        ext_local: &[b"extent"],
        ole_local: &[b"OLEObject", b"oleObject"],
        ink_local: &[b"contentPart", b"inkLst"],
        font_change_local: &[b"rPr"],
        // sectPr inside <w:body> ends one section; sectPr inside a <w:pPr>
        // (paragraph properties) is the inline section break form.
        section_break_local: &[b"sectPr"],
        // Standard US Letter is 12240 x 15840 twips ≈ 7.78 x 10.06 million
        // EMU. We use that as a reference; we'd rather miss a dominant image
        // than over-flag on docx where the page size is often not 8.5x11.
        unit_area_emu_sq: 7_772_400u128 * 10_058_400u128,
        image_dominance_threshold: config.image_dominance_threshold,
    }
}
