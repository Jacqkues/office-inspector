//! Integration tests over synthetic OOXML archives.
//!
//! We assemble minimal, hand-rolled docx/pptx/xlsx in-memory and feed them
//! through the public API to verify the full pipeline (zip → format detect →
//! per-format scan → classification cascade).

use std::io::{Cursor, Write};

use office_inspector::{
    DetectionConfig, OcrUnit, OfficeFormat, OfficeType, ScanStrategy, inspect_office_mem,
    inspect_office_mem_with_config,
};
use zip::{ZipWriter, write::SimpleFileOptions};

/// Build a zip archive in memory from a list of (name, content) parts.
fn zip_of(parts: &[(&str, &str)]) -> Vec<u8> {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut z = ZipWriter::new(&mut cursor);
        let opts: SimpleFileOptions = SimpleFileOptions::default();
        for (name, content) in parts {
            z.start_file(*name, opts).unwrap();
            z.write_all(content.as_bytes()).unwrap();
        }
        z.finish().unwrap();
    }
    cursor.into_inner()
}

const CT_TEXT_PPTX: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="xml" ContentType="application/xml"/>
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
</Types>"#;

const PRES_RELS_TEXT: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide2.xml"/>
</Relationships>"#;

const PRES_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<p:presentation xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <p:sldSz cx="12192000" cy="6858000"/>
  <p:sldIdLst>
    <p:sldId id="256" r:id="rId1"/>
    <p:sldId id="257" r:id="rId2"/>
  </p:sldIdLst>
</p:presentation>"#;

fn text_slide(body: &str) -> String {
    // Real PowerPoint splits prose across many <a:r><a:t> runs (one per
    // style change). To match the heuristic's "real text" threshold we
    // split on whitespace into individual runs.
    let runs: String = body
        .split_whitespace()
        .map(|w| format!("<a:r><a:rPr/><a:t>{w}</a:t></a:r>"))
        .collect();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <p:cSld><p:spTree>
    <p:sp><p:txBody>
      <a:p>{runs}</a:p>
    </p:txBody></p:sp>
  </p:spTree></p:cSld>
</p:sld>"#
    )
}

/// A slide where a single `<p:pic>` covers the whole slide and the only text
/// is an empty placeholder. This is the canonical "scan-in-PowerPoint" shape.
fn scan_slide() -> String {
    r#"<?xml version="1.0" encoding="UTF-8"?>
<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <p:cSld><p:spTree>
    <p:pic>
      <p:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="12192000" cy="6858000"/></a:xfrm></p:spPr>
    </p:pic>
  </p:spTree></p:cSld>
</p:sld>"#
        .to_string()
}

#[test]
fn pptx_text_only_is_text_based() {
    let body_a = "The quick brown fox jumps over the lazy dog. ".repeat(30);
    let body_b = "Sphinx of black quartz, judge my vow. ".repeat(30);
    let bytes = zip_of(&[
        ("[Content_Types].xml", CT_TEXT_PPTX),
        ("ppt/_rels/presentation.xml.rels", PRES_RELS_TEXT),
        ("ppt/presentation.xml", PRES_XML),
        ("ppt/slides/slide1.xml", &text_slide(&body_a)),
        ("ppt/slides/slide2.xml", &text_slide(&body_b)),
    ]);
    let result = inspect_office_mem(&bytes).expect("pptx parses");
    assert_eq!(result.format, OfficeFormat::Pptx);
    assert_eq!(result.unit_count, 2);
    assert_eq!(result.office_type, OfficeType::TextBased);
    assert!(!result.ocr_recommended);
    assert!(result.units_needing_ocr.is_empty());
}

#[test]
fn pptx_all_scans_is_scanned_or_image_based() {
    let bytes = zip_of(&[
        ("[Content_Types].xml", CT_TEXT_PPTX),
        ("ppt/_rels/presentation.xml.rels", PRES_RELS_TEXT),
        ("ppt/presentation.xml", PRES_XML),
        ("ppt/slides/slide1.xml", &scan_slide()),
        ("ppt/slides/slide2.xml", &scan_slide()),
    ]);
    let result = inspect_office_mem(&bytes).expect("pptx parses");
    assert!(matches!(
        result.office_type,
        OfficeType::Scanned | OfficeType::ImageBased | OfficeType::Mixed
    ));
    assert!(result.ocr_recommended);
    // Both slides should be flagged for OCR.
    let slides: Vec<u32> = result
        .units_needing_ocr
        .iter()
        .filter_map(|u| if let OcrUnit::Slide(n) = u { Some(*n) } else { None })
        .collect();
    assert_eq!(slides, vec![1, 2]);
}

#[test]
fn pptx_mixed_text_and_scan() {
    let body = "Lorem ipsum dolor sit amet consectetur adipiscing. ".repeat(20);
    let bytes = zip_of(&[
        ("[Content_Types].xml", CT_TEXT_PPTX),
        ("ppt/_rels/presentation.xml.rels", PRES_RELS_TEXT),
        ("ppt/presentation.xml", PRES_XML),
        ("ppt/slides/slide1.xml", &text_slide(&body)),
        ("ppt/slides/slide2.xml", &scan_slide()),
    ]);
    let result = inspect_office_mem_with_config(
        &bytes,
        DetectionConfig {
            strategy: ScanStrategy::Full,
            ..DetectionConfig::default()
        },
    )
    .expect("pptx parses");
    assert_eq!(result.office_type, OfficeType::Mixed);
    assert!(result.ocr_recommended);
    let slides: Vec<u32> = result
        .units_needing_ocr
        .iter()
        .filter_map(|u| if let OcrUnit::Slide(n) = u { Some(*n) } else { None })
        .collect();
    assert_eq!(slides, vec![2], "only the scan slide should need OCR");
}

#[test]
fn docx_text_only() {
    const CT: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="xml" ContentType="application/xml"/>
</Types>"#;
    let body_runs = (0..40)
        .map(|i| {
            format!(
                "<w:p><w:r><w:rPr/><w:t>paragraph {i} with quick brown fox content</w:t></w:r></w:p>"
            )
        })
        .collect::<String>();
    let doc = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    {body_runs}
    <w:sectPr/>
  </w:body>
</w:document>"#
    );
    let bytes = zip_of(&[("[Content_Types].xml", CT), ("word/document.xml", &doc)]);
    let result = inspect_office_mem(&bytes).expect("docx parses");
    assert_eq!(result.format, OfficeFormat::Docx);
    assert_eq!(result.office_type, OfficeType::TextBased);
    assert!(!result.ocr_recommended);
}

#[test]
fn xlsx_text_sheet() {
    const CT: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="xml" ContentType="application/xml"/>
</Types>"#;
    const WB_RELS: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
</Relationships>"#;
    const WB: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets><sheet name="Data" sheetId="1" r:id="rId1"/></sheets>
</workbook>"#;
    let cells: String = (1..=50)
        .map(|i| format!("<row><c><v>{i}</v></c></row>"))
        .collect();
    let sheet = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>{cells}</sheetData>
</worksheet>"#
    );
    let bytes = zip_of(&[
        ("[Content_Types].xml", CT),
        ("xl/_rels/workbook.xml.rels", WB_RELS),
        ("xl/workbook.xml", WB),
        ("xl/worksheets/sheet1.xml", &sheet),
    ]);
    let result = inspect_office_mem(&bytes).expect("xlsx parses");
    assert_eq!(result.format, OfficeFormat::Xlsx);
    assert_eq!(result.unit_count, 1);
    assert_eq!(result.office_type, OfficeType::TextBased);
}

#[test]
fn pdf_inspector_parity_helpers() {
    // Build a deck where slide 2 is the scan slide. After inspection,
    // pages_needing_ocr() should return [2] — the same shape pdf-inspector
    // would emit for an equivalent 2-page mixed PDF.
    let body = "Lorem ipsum dolor sit amet consectetur adipiscing. ".repeat(20);
    let bytes = zip_of(&[
        ("[Content_Types].xml", CT_TEXT_PPTX),
        ("ppt/_rels/presentation.xml.rels", PRES_RELS_TEXT),
        ("ppt/presentation.xml", PRES_XML),
        ("ppt/slides/slide1.xml", &text_slide(&body)),
        ("ppt/slides/slide2.xml", &scan_slide()),
    ]);
    let result = inspect_office_mem_with_config(
        &bytes,
        DetectionConfig {
            strategy: ScanStrategy::Full,
            ..DetectionConfig::default()
        },
    )
    .expect("pptx parses");

    // Field aliases line up with the underlying values.
    assert_eq!(result.page_count(), result.unit_count);
    assert_eq!(result.pages_sampled(), result.units_sampled);
    assert_eq!(result.pages_with_text(), result.units_with_text);

    // Projection to pdf-inspector's Vec<u32> shape.
    assert_eq!(result.pages_needing_ocr(), vec![2]);

    // OcrUnit::as_page_number contract: Slide/Section yield a number, others
    // return None.
    assert_eq!(OcrUnit::Slide(7).as_page_number(), Some(7));
    assert_eq!(OcrUnit::Section(3).as_page_number(), Some(3));
    assert_eq!(OcrUnit::Sheet("Q1".into()).as_page_number(), None);
    assert_eq!(
        OcrUnit::EmbeddedPdf {
            part: "word/embeddings/embed1.pdf".into()
        }
        .as_page_number(),
        None
    );
}

#[test]
fn detects_not_ooxml() {
    let bytes = zip_of(&[("README.txt", "not an office doc")]);
    let err = inspect_office_mem(&bytes).unwrap_err();
    assert!(
        matches!(
            err,
            office_inspector::OfficeError::NotOoxml
                | office_inspector::OfficeError::UnsupportedFormat
        ),
        "got {err:?}"
    );
}
