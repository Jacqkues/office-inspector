//! Orchestration and classification cascade. The actual XML scanning per
//! format lives in [`pptx`], [`docx`], and [`xlsx`].

use std::io::{Read, Seek};

use zip::ZipArchive;

use crate::error::OfficeError;
use crate::ooxml::{distribute_units, list_embedded_pdf_parts, read_title};
use crate::scan::UnitAnalysis;
use crate::types::{
    DetectionConfig, OcrUnit, OfficeFormat, OfficeType, OfficeTypeResult, ScanStrategy,
};

pub(crate) mod docx;
pub(crate) mod pptx;
pub(crate) mod xlsx;

/// Run detection on a freshly-opened archive of a known format.
pub(crate) fn run<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    format: OfficeFormat,
    config: &DetectionConfig,
) -> Result<OfficeTypeResult, OfficeError> {
    // 1. Discover the ordered list of units. Each format produces its own list
    //    of opaque "unit handles" that the per-format scanner can dereference.
    //    For pptx/xlsx the handle is a part path; for docx it's a section index
    //    inside the single document.xml part.
    let units: Vec<UnitHandle> = match format {
        OfficeFormat::Pptx => pptx::list_units(archive)?,
        OfficeFormat::Docx => docx::list_units(archive)?,
        OfficeFormat::Xlsx => xlsx::list_units(archive)?,
    };

    let total_units = units.len() as u32;
    if total_units == 0 {
        return Ok(OfficeTypeResult {
            format,
            office_type: OfficeType::TextBased,
            unit_count: 0,
            units_sampled: 0,
            units_with_text: 0,
            units_with_images: 0,
            images_detected: 0,
            has_significant_images: false,
            confidence: 0.0,
            title: read_title(archive),
            ocr_recommended: false,
            units_needing_ocr: Vec::new(),
        });
    }

    // 2. Pick which units to sample.
    let (sample_indices, allow_early_exit) = match &config.strategy {
        ScanStrategy::Full => ((1..=total_units).collect::<Vec<_>>(), false),
        ScanStrategy::EarlyExit => ((1..=total_units).collect::<Vec<_>>(), true),
        ScanStrategy::Sample(n) => (distribute_units((*n).min(total_units), total_units), false),
        ScanStrategy::Units(list) => {
            let mut filtered: Vec<u32> = list
                .iter()
                .copied()
                .filter(|p| *p >= 1 && *p <= total_units)
                .collect();
            filtered.sort();
            filtered.dedup();
            (filtered, false)
        }
    };

    // 3. Scan sampled units and accumulate signals.
    let mut analyses: Vec<(u32, UnitAnalysis)> = Vec::with_capacity(sample_indices.len());
    for unit_no in &sample_indices {
        let handle = &units[(*unit_no as usize) - 1];
        let analysis = match format {
            OfficeFormat::Pptx => pptx::scan_unit(archive, handle, config)?,
            OfficeFormat::Docx => docx::scan_unit(archive, handle, config)?,
            OfficeFormat::Xlsx => xlsx::scan_unit(archive, handle, config)?,
        };
        log::debug!(
            "unit {}: runs={} chars={} images={} ole={} ink={} font_changes={} alphanum={} template={}",
            unit_no,
            analysis.text_runs,
            analysis.text_chars,
            analysis.image_count,
            analysis.ole_count,
            analysis.has_ink,
            analysis.font_changes,
            analysis.unique_alphanum,
            analysis.has_template_image,
        );
        let is_text_unit = unit_has_text(&analysis, config);
        analyses.push((*unit_no, analysis));
        // EarlyExit semantics from pdf-inspector: stop scanning once we see a
        // unit that clearly isn't text-bearing — there's no point continuing
        // if the caller only wanted to route TextBased docs to fast extraction.
        if allow_early_exit && !is_text_unit {
            let last = analyses.last().expect("just pushed");
            if last.1.image_count > 0 || last.1.has_template_image || last.1.has_ink {
                break;
            }
        }
    }

    // 4. Classify.
    let mut units_with_text = 0u32;
    let mut units_with_images = 0u32;
    let mut units_with_template = 0u32;
    let mut units_with_significant = 0u32;
    let mut units_with_ink = 0u32;
    let mut total_text_runs = 0u32;
    let mut total_images = 0u32;
    let mut newspaper_units = 0u32;
    for (_, a) in &analyses {
        if unit_has_text(a, config) {
            units_with_text += 1;
        }
        if a.image_count > 0 {
            units_with_images += 1;
        }
        if a.largest_image_dominance >= config.significant_image_threshold {
            units_with_significant += 1;
        }
        total_images = total_images.saturating_add(a.image_count);
        // Only count a unit as template-image-dominated if it looks like a scan
        // (single dominant image + little text). Mirrors pdf-inspector's
        // `pages_with_template_images` gate.
        if a.has_template_image
            && a.image_count <= 1
            && a.text_runs < 50
            && a.unique_alphanum < 10
        {
            units_with_template += 1;
        }
        if a.has_ink {
            units_with_ink += 1;
        }
        total_text_runs = total_text_runs.saturating_add(a.text_runs);
        // Newspaper-style override: many runs + many font changes + low ratio
        // of font changes to runs. Lifted directly from pdf-inspector's
        // newspaper detector.
        if a.text_runs >= config.newspaper_min_runs
            && a.font_changes >= config.newspaper_min_font_changes
        {
            let ratio = a.font_changes as f32 / a.text_runs.max(1) as f32;
            if ratio < 0.15 {
                newspaper_units += 1;
            }
        }
    }
    let units_sampled = analyses.len() as u32;
    let text_ratio = if units_sampled > 0 {
        units_with_text as f32 / units_sampled as f32
    } else {
        0.0
    };
    let template_ratio = if units_sampled > 0 {
        units_with_template as f32 / units_sampled as f32
    } else {
        0.0
    };
    let has_template_units = units_with_template > 0;
    let has_significant_images = units_with_significant > 0;

    let (office_type, confidence, mut ocr_recommended) =
        if has_template_units && units_with_text > 0 {
            (OfficeType::Mixed, 0.5 + 0.3 * (1.0 - template_ratio), true)
        } else if has_significant_images && units_with_text > 0 {
            // Doc has extractable prose AND at least one figure/screenshot
            // big enough to plausibly hold OCR-worthy text. Classified as
            // Mixed so the caller can route the unit to OCR while still
            // keeping the body-text extraction.
            (OfficeType::Mixed, 0.65, true)
        } else if text_ratio >= config.text_unit_ratio_threshold {
            (OfficeType::TextBased, text_ratio, false)
        } else if units_with_text == 0 && (units_with_images > 0 || units_with_ink > 0) {
            if total_text_runs == 0 {
                (OfficeType::Scanned, 0.95, true)
            } else {
                (OfficeType::ImageBased, 0.8, true)
            }
        } else if units_with_text > 0 && (units_with_images > 0 || units_with_ink > 0) {
            (OfficeType::Mixed, 0.7, true)
        } else if total_text_runs == 0 {
            (OfficeType::Scanned, 0.9, true)
        } else {
            (OfficeType::TextBased, text_ratio.max(0.5), false)
        };

    // Newspaper override: even TextBased docs may need OCR if dense styled.
    if office_type == OfficeType::TextBased && units_sampled >= 3 {
        let newspaper_ratio = newspaper_units as f32 / units_sampled as f32;
        if newspaper_ratio >= 0.5 {
            log::debug!(
                "newspaper layout detected: {}/{} sampled units — OCR recommended",
                newspaper_units, units_sampled
            );
            ocr_recommended = true;
        }
    }

    // 5. Build the per-unit OCR list.
    let mut units_needing_ocr = match office_type {
        OfficeType::TextBased => Vec::new(),
        OfficeType::Scanned | OfficeType::ImageBased => (1..=total_units)
            .map(|n| unit_handle_to_ocr(&units, n))
            .collect(),
        OfficeType::Mixed => {
            let mut out = Vec::new();
            // For Mixed we want a verdict for *every* unit, not just sampled
            // ones. Cheaper to re-scan the misses than to widen the sample.
            for unit_no in 1..=total_units {
                let analysis = if let Some((_, cached)) =
                    analyses.iter().find(|(n, _)| *n == unit_no)
                {
                    cached.clone()
                } else {
                    let handle = &units[(unit_no as usize) - 1];
                    match format {
                        OfficeFormat::Pptx => pptx::scan_unit(archive, handle, config)?,
                        OfficeFormat::Docx => docx::scan_unit(archive, handle, config)?,
                        OfficeFormat::Xlsx => xlsx::scan_unit(archive, handle, config)?,
                    }
                };
                // For docx, when a section is flagged *only* because of a
                // significant image we emit per-image OcrUnits instead — far
                // more actionable than "section 1" since docx has no real
                // notion of page boundaries.
                if matches!(format, OfficeFormat::Docx)
                    && unit_needs_ocr_for_significant_image_only(&analysis, config)
                {
                    continue;
                }
                if unit_needs_ocr(&analysis, config) {
                    out.push(unit_handle_to_ocr(&units, unit_no));
                }
            }
            // Docx-specific: collect per-image OCR units for every drawing
            // whose extent crosses the significance threshold. Includes a
            // `page_hint` derived from `<w:lastRenderedPageBreak/>` markers
            // when Word saved layout info.
            if matches!(format, OfficeFormat::Docx) && has_significant_images {
                let images = docx::collect_significant_images(archive, config)?;
                out.extend(images);
            }
            out
        }
    };

    // 6. Embedded PDFs surface as extra OCR entries regardless of verdict.
    for part in list_embedded_pdf_parts(archive) {
        units_needing_ocr.push(OcrUnit::EmbeddedPdf { part });
    }

    Ok(OfficeTypeResult {
        format,
        office_type,
        unit_count: total_units,
        units_sampled,
        units_with_text,
        units_with_images,
        images_detected: total_images,
        has_significant_images,
        confidence: confidence.clamp(0.0, 1.0),
        title: read_title(archive),
        ocr_recommended,
        units_needing_ocr,
    })
}

/// Whether a unit counts as having real text. Mirrors pdf-inspector's check:
/// enough runs, enough diverse characters, not image-dominated.
pub(crate) fn unit_has_text(a: &UnitAnalysis, config: &DetectionConfig) -> bool {
    let effective_min = if a.image_count > 0 {
        config.min_text_runs_per_unit.max(10)
    } else {
        config.min_text_runs_per_unit
    };
    let is_image_dominated =
        a.image_count > 10 && a.image_count > a.text_runs.saturating_mul(3);
    a.text_runs >= effective_min && !is_image_dominated && a.unique_alphanum >= 5
}

/// True when the unit would only land in `units_needing_ocr` because it
/// contains a significant image (no template scan, no ink, no orphan OLE).
/// We use this in the docx Mixed branch to suppress the synthetic
/// `Section(N)` entry — it gets replaced by per-image OcrUnits.
pub(crate) fn unit_needs_ocr_for_significant_image_only(
    a: &UnitAnalysis,
    config: &DetectionConfig,
) -> bool {
    if a.largest_image_dominance < config.significant_image_threshold {
        return false;
    }
    let looks_like_scan =
        a.image_count <= 1 && a.text_runs < 50 && a.unique_alphanum < 10;
    let other_trigger = (a.has_template_image && looks_like_scan)
        || a.has_ink
        || (a.text_runs < config.min_text_runs_per_unit && a.image_count > 0)
        || (a.text_runs == 0 && a.ole_count > 0);
    !other_trigger
}

/// Whether a unit needs OCR for full extraction. Used to populate
/// `units_needing_ocr` for Mixed docs.
pub(crate) fn unit_needs_ocr(a: &UnitAnalysis, config: &DetectionConfig) -> bool {
    let looks_like_scan =
        a.image_count <= 1 && a.text_runs < 50 && a.unique_alphanum < 10;
    (a.has_template_image && looks_like_scan)
        || a.has_ink
        || (a.text_runs < config.min_text_runs_per_unit && a.image_count > 0)
        || (a.text_runs == 0 && a.ole_count > 0)
        // A unit with a "significant" figure (15%+ of page area by default)
        // is worth surfacing in the OCR list even if its prose extracts
        // cleanly — the figure itself likely contains text.
        || a.largest_image_dominance >= config.significant_image_threshold
}

/// Internal handle describing one unit. The variant matches the format.
#[derive(Debug, Clone)]
pub(crate) enum UnitHandle {
    /// pptx: 1-indexed slide number + part path.
    Slide { number: u32, part: String },
    /// xlsx: 1-indexed sheet number, display name, part path.
    Sheet {
        #[allow(dead_code)]
        number: u32,
        name: String,
        part: String,
    },
    /// docx: section index inside document.xml.
    Section { number: u32 },
}

fn unit_handle_to_ocr(units: &[UnitHandle], unit_no: u32) -> OcrUnit {
    match &units[(unit_no as usize) - 1] {
        UnitHandle::Slide { number, .. } => OcrUnit::Slide(*number),
        UnitHandle::Sheet { name, .. } => OcrUnit::Sheet(name.clone()),
        UnitHandle::Section { number } => OcrUnit::Section(*number),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> DetectionConfig {
        DetectionConfig::default()
    }

    fn text_unit() -> UnitAnalysis {
        UnitAnalysis {
            text_runs: 80,
            text_chars: 800,
            unique_alphanum: 30,
            ..Default::default()
        }
    }

    fn scan_only_unit() -> UnitAnalysis {
        UnitAnalysis {
            text_runs: 0,
            image_count: 1,
            has_template_image: true,
            image_area_emu_sq: 9144000u128 * 6858000u128,
            ..Default::default()
        }
    }

    #[test]
    fn text_unit_passes_threshold() {
        assert!(unit_has_text(&text_unit(), &cfg()));
    }

    #[test]
    fn scan_unit_fails_threshold() {
        assert!(!unit_has_text(&scan_only_unit(), &cfg()));
        assert!(unit_needs_ocr(&scan_only_unit(), &cfg()));
    }

    #[test]
    fn image_dominated_unit_rejected() {
        let mut a = text_unit();
        a.image_count = 100;
        a.text_runs = 10;
        assert!(!unit_has_text(&a, &cfg()));
    }

    #[test]
    fn ink_triggers_ocr() {
        let mut a = UnitAnalysis::default();
        a.has_ink = true;
        a.text_runs = 200;
        a.unique_alphanum = 30;
        assert!(unit_needs_ocr(&a, &cfg()));
    }
}
