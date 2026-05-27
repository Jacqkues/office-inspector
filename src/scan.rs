//! Shared streaming-XML scan primitives.
//!
//! The detectors run a small state machine over each OOXML part (one part per
//! slide / sheet / section) and accumulate a [`UnitAnalysis`] of signals.
//! No DOM, no allocations beyond the quick-xml buffer and the unique-byte set.

use std::collections::HashSet;
use std::io::Cursor;

use quick_xml::events::{BytesStart, Event};
use quick_xml::reader::Reader;

/// Per-unit signals, mirroring pdf-inspector's `PageAnalysis`. Each field has
/// a 1:1 mapping to a PDF concept (see crate-level docs).
#[derive(Debug, Clone, Default)]
pub(crate) struct UnitAnalysis {
    /// `<w:t>` / `<a:t>` / `<t>` run count. ≈ pdf `Tj+TJ` op count.
    pub(crate) text_runs: u32,
    /// Total number of characters in those runs.
    pub(crate) text_chars: u32,
    /// Unique alphanumeric ASCII bytes across all runs.
    pub(crate) unique_alphanum: u32,
    /// Image references (`<a:blip>` / `<v:imagedata>`).
    pub(crate) image_count: u32,
    /// Sum of image extents (`cx * cy`) in EMU^2.
    pub(crate) image_area_emu_sq: u128,
    /// Whether any single image covers more than the dominance threshold.
    pub(crate) has_template_image: bool,
    /// Maximum image-extent-to-unit-area ratio observed on this unit, in
    /// `[0.0, 1.0]`. Used to detect "significant" figures (e.g. a 30% page
    /// screenshot) that fall below the 50% template threshold but are still
    /// content the caller probably wants to OCR.
    pub(crate) largest_image_dominance: f32,
    /// OLE objects (`<o:OLEObject>` / `<p:oleObj>` / `<oleObject>`).
    pub(crate) ole_count: u32,
    /// Ink annotations (`<inkLst>` / `<contentPart>` / `<inkml>`).
    pub(crate) has_ink: bool,
    /// Font change count (≈ `Tf` operator count in pdf).
    pub(crate) font_changes: u32,
}

/// Extract the local name (without namespace prefix) from a quick-xml name.
#[inline]
pub(crate) fn local_name(name: &[u8]) -> &[u8] {
    match name.iter().position(|&b| b == b':') {
        Some(idx) => &name[idx + 1..],
        None => name,
    }
}

/// Look up an attribute on a start tag and parse it as `u64`.
pub(crate) fn attr_u64(e: &BytesStart, key: &[u8]) -> Option<u64> {
    for attr in e.attributes().flatten() {
        if attr.key.as_ref() == key {
            return std::str::from_utf8(&attr.value).ok()?.parse().ok();
        }
    }
    None
}

/// Configuration controlling which OOXML tags map to which signal. Different
/// formats use slightly different vocabularies, so we parameterise the scan
/// instead of duplicating the loop three times.
pub(crate) struct ScanVocab {
    /// Local names whose text content counts as a "run". For docx: `w:t`,
    /// pptx: `a:t`, xlsx sharedStrings: `t`.
    pub(crate) text_local: &'static [&'static [u8]],
    /// Local names that mark the start of an image container scope. Image
    /// extents are only counted while inside such a scope.
    pub(crate) image_scope_local: &'static [&'static [u8]],
    /// Local name of the image-extent element (`ext` or `extent`).
    pub(crate) ext_local: &'static [&'static [u8]],
    /// Local names that count as OLE references.
    pub(crate) ole_local: &'static [&'static [u8]],
    /// Local names that indicate ink content.
    pub(crate) ink_local: &'static [&'static [u8]],
    /// Local names that count as font/style changes. Defaults to run-properties
    /// (`rPr`) since those bracket per-run formatting.
    pub(crate) font_change_local: &'static [&'static [u8]],
    /// Local name that signals a new sub-unit boundary inside a part. Only
    /// used by docx for `<w:sectPr>`. Empty for pptx/xlsx.
    pub(crate) section_break_local: &'static [&'static [u8]],
    /// Unit area in EMU squared, used for image-dominance detection. Set to
    /// `0` for xlsx (no fixed area) — dominance is disabled in that case.
    pub(crate) unit_area_emu_sq: u128,
    /// Threshold in `[0.0, 1.0]` for a single image to be considered dominant.
    pub(crate) image_dominance_threshold: f32,
}

/// Output of a part scan. Always one entry; section-aware scans (docx) may
/// produce multiple entries split by `<w:sectPr>`.
pub(crate) struct ScanOutput {
    pub(crate) units: Vec<UnitAnalysis>,
}

/// Scan one OOXML part and produce one or more [`UnitAnalysis`] entries.
///
/// `split_on_section_break = true` produces a new unit each time a section
/// break tag is encountered (docx use case). Otherwise everything funnels into
/// a single unit.
pub(crate) fn scan_part(
    xml: &[u8],
    vocab: &ScanVocab,
    split_on_section_break: bool,
) -> ScanOutput {
    let mut reader = Reader::from_reader(Cursor::new(xml));
    reader.config_mut().trim_text(false);

    let mut units: Vec<UnitAnalysis> = vec![UnitAnalysis::default()];
    let mut alphanum_seen: HashSet<u8> = HashSet::new();
    let mut buf = Vec::new();

    let mut in_text_depth: u32 = 0;
    let mut image_scope_depth: u32 = 0;

    // Iterate quick-xml events. Errors abort the scan but preserve partial
    // analysis — important for malformed but salvageable documents.
    loop {
        let event = match reader.read_event_into(&mut buf) {
            Ok(ev) => ev,
            Err(err) => {
                log::debug!("xml scan stopped: {err}");
                break;
            }
        };

        match event {
            Event::Start(e) => {
                let local = local_name(e.name().as_ref()).to_owned();
                let local_slice = local.as_slice();
                let current = units.last_mut().expect("at least one unit");

                if vocab.text_local.contains(&local_slice) {
                    current.text_runs = current.text_runs.saturating_add(1);
                    in_text_depth = in_text_depth.saturating_add(1);
                }
                if vocab.image_scope_local.contains(&local_slice) {
                    image_scope_depth = image_scope_depth.saturating_add(1);
                    current.image_count = current.image_count.saturating_add(1);
                }
                if image_scope_depth > 0
                    && vocab.ext_local.contains(&local_slice)
                {
                    let cx = attr_u64(&e, b"cx").unwrap_or(0) as u128;
                    let cy = attr_u64(&e, b"cy").unwrap_or(0) as u128;
                    if cx > 0 && cy > 0 {
                        let area = cx.saturating_mul(cy);
                        current.image_area_emu_sq =
                            current.image_area_emu_sq.saturating_add(area);
                        if vocab.unit_area_emu_sq > 0 {
                            let dominance =
                                (area as f64 / vocab.unit_area_emu_sq as f64) as f32;
                            if dominance > current.largest_image_dominance {
                                current.largest_image_dominance = dominance;
                            }
                            if dominance >= vocab.image_dominance_threshold {
                                current.has_template_image = true;
                            }
                        }
                    }
                }
                if vocab.ole_local.contains(&local_slice) {
                    current.ole_count = current.ole_count.saturating_add(1);
                }
                if vocab.ink_local.contains(&local_slice) {
                    current.has_ink = true;
                }
                if vocab.font_change_local.contains(&local_slice) {
                    current.font_changes = current.font_changes.saturating_add(1);
                }
                if split_on_section_break
                    && vocab.section_break_local.contains(&local_slice)
                {
                    // sectPr inside a paragraph closes the current section. Flush
                    // the alphanum set, start a fresh unit.
                    current.unique_alphanum = alphanum_seen.len() as u32;
                    alphanum_seen.clear();
                    units.push(UnitAnalysis::default());
                }
            }
            Event::End(e) => {
                let local = local_name(e.name().as_ref()).to_owned();
                let local_slice = local.as_slice();
                if vocab.text_local.contains(&local_slice)
                    && in_text_depth > 0
                {
                    in_text_depth -= 1;
                }
                if vocab.image_scope_local.contains(&local_slice)
                    && image_scope_depth > 0
                {
                    image_scope_depth -= 1;
                }
            }
            Event::Empty(e) => {
                let local = local_name(e.name().as_ref()).to_owned();
                let local_slice = local.as_slice();
                let current = units.last_mut().expect("at least one unit");

                if image_scope_depth > 0
                    && vocab.ext_local.contains(&local_slice)
                {
                    let cx = attr_u64(&e, b"cx").unwrap_or(0) as u128;
                    let cy = attr_u64(&e, b"cy").unwrap_or(0) as u128;
                    if cx > 0 && cy > 0 {
                        let area = cx.saturating_mul(cy);
                        current.image_area_emu_sq =
                            current.image_area_emu_sq.saturating_add(area);
                        if vocab.unit_area_emu_sq > 0 {
                            let dominance =
                                (area as f64 / vocab.unit_area_emu_sq as f64) as f32;
                            if dominance > current.largest_image_dominance {
                                current.largest_image_dominance = dominance;
                            }
                            if dominance >= vocab.image_dominance_threshold {
                                current.has_template_image = true;
                            }
                        }
                    }
                }
                if vocab.ole_local.contains(&local_slice) {
                    current.ole_count = current.ole_count.saturating_add(1);
                }
                if vocab.ink_local.contains(&local_slice) {
                    current.has_ink = true;
                }
                if vocab.font_change_local.contains(&local_slice) {
                    current.font_changes = current.font_changes.saturating_add(1);
                }
                if split_on_section_break
                    && vocab.section_break_local.contains(&local_slice)
                {
                    let cur = units.last_mut().expect("at least one unit");
                    cur.unique_alphanum = alphanum_seen.len() as u32;
                    alphanum_seen.clear();
                    units.push(UnitAnalysis::default());
                }
            }
            Event::Text(e)
                if in_text_depth > 0 => {
                    let current = units.last_mut().expect("at least one unit");
                    // quick-xml 0.40 splits decoding from entity-unescaping.
                    // We're computing fuzzy heuristics (char count, alphanum
                    // diversity); raw decoded text is good enough — entity
                    // references like &amp; would count as 5 chars instead of
                    // 1, which doesn't change classification.
                    if let Ok(raw) = e.decode() {
                        let s: &str = raw.as_ref();
                        current.text_chars =
                            current.text_chars.saturating_add(s.chars().count() as u32);
                        for b in s.bytes() {
                            if b.is_ascii_alphanumeric() {
                                alphanum_seen.insert(b);
                            }
                        }
                    }
                }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }

    // Flush alphanum into the last unit. If split-on-section produced an empty
    // trailing unit, drop it.
    if let Some(last) = units.last_mut() {
        last.unique_alphanum = alphanum_seen.len() as u32;
    }
    if split_on_section_break && units.len() > 1
        && let Some(last) = units.last()
            && is_empty(last)
        {
            units.pop();
        }

    ScanOutput { units }
}

fn is_empty(u: &UnitAnalysis) -> bool {
    u.text_runs == 0
        && u.image_count == 0
        && u.ole_count == 0
        && !u.has_ink
        && u.font_changes == 0
        && u.image_area_emu_sq == 0
}
