//! Content extraction → Markdown.
//!
//! This is the sibling feature of detection: rather than classifying whether
//! a document needs OCR, it walks the OOXML parts and produces a clean
//! Markdown rendering of the document body. Coverage is intentionally narrow:
//!
//! - pptx: one `## Slide N` section per slide, paragraphs and bullet lists.
//! - docx: heading styles 1–6, bullet/numbered lists, **bold** / *italic*.
//! - xlsx: one `## Sheet Name` section per sheet, rendered as a Markdown
//!   table with `sharedStrings.xml` resolved.
//!
//! Tables in docx and rich features like images, charts, OLE, ink, and
//! per-character font work are not extracted — those are exactly the things
//! that route a document to OCR via [`crate::inspect_office`].

use std::fs;
use std::io::{Cursor, Read, Seek};
use std::path::Path;

use quick_xml::events::{BytesStart, Event};
use quick_xml::reader::Reader;
use zip::ZipArchive;

use crate::cleanup::{self, CleanupPreset};
use crate::detector::UnitHandle;
use crate::detector::{docx as docx_det, pptx as pptx_det, xlsx as xlsx_det};
use crate::error::OfficeError;
use crate::ooxml::{detect_format, read_part};
use crate::scan::local_name;
use crate::types::OfficeFormat;

/// Extract the document body as Markdown from a file on disk.
pub fn extract_markdown<P: AsRef<Path>>(path: P) -> Result<String, OfficeError> {
    let bytes = fs::read(path.as_ref())?;
    extract_markdown_mem(&bytes)
}

/// Extract the document body as Markdown from a buffer already in memory.
pub fn extract_markdown_mem(buffer: &[u8]) -> Result<String, OfficeError> {
    let cursor = Cursor::new(buffer);
    let mut archive = ZipArchive::new(cursor)?;
    let format = detect_format(&mut archive)?;
    match format {
        OfficeFormat::Pptx => extract_pptx(&mut archive),
        OfficeFormat::Docx => extract_docx(&mut archive),
        OfficeFormat::Xlsx => extract_xlsx(&mut archive),
    }
}

/// Extract as Markdown, then apply a cleanup preset.
///
/// Cleanup is run *after* full extraction so it sees the entire document.
/// For LLM ingestion pipelines, prefer [`CleanupPreset::Aggressive`].
pub fn extract_markdown_with_cleanup<P: AsRef<Path>>(
    path: P,
    preset: CleanupPreset,
) -> Result<String, OfficeError> {
    let raw = extract_markdown(path)?;
    Ok(cleanup::clean(&raw, preset))
}

/// In-memory variant of [`extract_markdown_with_cleanup`].
pub fn extract_markdown_mem_with_cleanup(
    buffer: &[u8],
    preset: CleanupPreset,
) -> Result<String, OfficeError> {
    let raw = extract_markdown_mem(buffer)?;
    Ok(cleanup::clean(&raw, preset))
}

// ── pptx ──────────────────────────────────────────────────────────────

fn extract_pptx<R: Read + Seek>(archive: &mut ZipArchive<R>) -> Result<String, OfficeError> {
    let units = pptx_det::list_units(archive)?;
    let mut out = String::new();
    for handle in &units {
        let (number, part) = match handle {
            UnitHandle::Slide { number, part } => (*number, part.as_str()),
            _ => continue,
        };
        let Some(xml) = read_part(archive, part)? else {
            continue;
        };
        out.push_str(&format!("## Slide {number}\n\n"));
        write_pptx_slide(&xml, &mut out);
        if !out.ends_with("\n\n") {
            out.push('\n');
        }
    }
    Ok(out.trim_end().to_string() + "\n")
}

/// Walk one slide's XML and emit Markdown paragraphs.
///
/// Each `<a:p>` becomes one paragraph. If the paragraph properties carry a
/// bullet glyph (`<a:buChar>`) or auto-numbering (`<a:buAutoNum>`), it is
/// emitted as `- text`. Otherwise it's a plain paragraph.
fn write_pptx_slide(xml: &[u8], out: &mut String) {
    let mut reader = Reader::from_reader(Cursor::new(xml));
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();

    let mut in_text = false;
    let mut in_para = false;
    let mut is_bullet = false;
    let mut bold = false;
    let mut italic = false;
    let mut para = String::new();
    let mut style = StyleState::default();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match local_name(e.name().as_ref()) {
                b"p" => {
                    in_para = true;
                    is_bullet = false;
                    para.clear();
                    style = StyleState::default();
                }
                b"r" => {
                    bold = false;
                    italic = false;
                }
                b"rPr" => {
                    bold = attr_truthy(&e, b"b");
                    italic = attr_truthy(&e, b"i");
                }
                b"t" => in_text = true,
                _ => {}
            },
            Ok(Event::Empty(e)) => match local_name(e.name().as_ref()) {
                b"buChar" | b"buAutoNum" => {
                    if in_para {
                        is_bullet = true;
                    }
                }
                b"rPr" => {
                    bold = attr_truthy(&e, b"b");
                    italic = attr_truthy(&e, b"i");
                }
                _ => {}
            },
            Ok(Event::End(e)) => match local_name(e.name().as_ref()) {
                b"t" => in_text = false,
                b"p" => {
                    close_styles(&mut para, &mut style);
                    let trimmed = para.trim();
                    if !trimmed.is_empty() {
                        if is_bullet {
                            out.push_str("- ");
                        }
                        out.push_str(trimmed);
                        out.push_str("\n\n");
                    }
                    in_para = false;
                }
                _ => {}
            },
            Ok(Event::Text(t)) => {
                if in_text
                    && let Ok(s) = t.decode()
                {
                    push_run(&mut para, s.as_ref(), bold, italic, &mut style);
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
}

// ── docx ──────────────────────────────────────────────────────────────

fn extract_docx<R: Read + Seek>(archive: &mut ZipArchive<R>) -> Result<String, OfficeError> {
    let units = docx_det::list_units(archive)?;
    let xml = read_part(archive, "word/document.xml")?
        .ok_or_else(|| OfficeError::Malformed("missing word/document.xml".into()))?;

    let mut out = String::new();
    if units.len() > 1 {
        // Multi-section docs: emit a "## Section N" header before each section.
        // We re-scan the document and switch sections on `<w:sectPr>`.
        write_docx(&xml, &mut out, true);
    } else {
        write_docx(&xml, &mut out, false);
    }
    Ok(out.trim_end().to_string() + "\n")
}

/// Walk word/document.xml events and emit Markdown.
///
/// Tracked per-paragraph state:
/// - heading level (`<w:pStyle w:val="Heading1..6"/>`)
/// - bullet/numbered (`<w:numPr/>`)
/// - bold / italic per run (`<w:b/>` `<w:i/>` in `<w:rPr>`)
fn write_docx(xml: &[u8], out: &mut String, emit_section_headers: bool) {
    let mut reader = Reader::from_reader(Cursor::new(xml));
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();

    let mut section_no: u32 = 1;
    if emit_section_headers {
        out.push_str("## Section 1\n\n");
    }

    let mut in_text = false;
    let mut in_para = false;
    let mut heading_level: u8 = 0;
    let mut is_list = false;
    let mut bold = false;
    let mut italic = false;
    let mut para = String::new();
    let mut style = StyleState::default();

    // `<w:b w:val="false"/>` is a real form that turns bold off. Treat any
    // attribute named `val` equal to "false" / "0" as a negation.
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match local_name(e.name().as_ref()) {
                b"p" => {
                    in_para = true;
                    heading_level = 0;
                    is_list = false;
                    para.clear();
                    style = StyleState::default();
                }
                b"r" => {
                    bold = false;
                    italic = false;
                }
                b"t" => in_text = true,
                _ => {}
            },
            Ok(Event::Empty(e)) => match local_name(e.name().as_ref()) {
                b"pStyle" => {
                    if let Some(v) = attr_value(&e, b"val")
                        && let Some(n) = heading_from_style(&v)
                    {
                        heading_level = n;
                    }
                }
                b"numPr" => is_list = true,
                b"b" => bold = !attr_is_false(&e),
                b"i" => italic = !attr_is_false(&e),
                b"sectPr" => {
                    // Body-level <w:sectPr/> arrives AFTER the last <w:p>
                    // closed (which already flushed). Don't re-flush — that
                    // duplicates the final paragraph. Just advance the
                    // section counter.
                    if emit_section_headers {
                        section_no += 1;
                        out.push_str(&format!("\n## Section {section_no}\n\n"));
                    }
                }
                _ => {}
            },
            Ok(Event::End(e)) => match local_name(e.name().as_ref()) {
                b"t" => in_text = false,
                b"p" => {
                    close_styles(&mut para, &mut style);
                    flush_docx_para(out, &para, heading_level, is_list);
                    para.clear();
                    in_para = false;
                }
                b"sectPr" if emit_section_headers => {
                    // Block-level sectPr (inside body) ends the section. Same
                    // logic as the empty-tag form.
                    section_no += 1;
                    out.push_str(&format!("\n## Section {section_no}\n\n"));
                }
                _ => {}
            },
            Ok(Event::Text(t)) => {
                if in_text
                    && let Ok(s) = t.decode()
                {
                    push_run(&mut para, s.as_ref(), bold, italic, &mut style);
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    // Drop the trailing empty section header we may have emitted after the
    // last `<w:sectPr>`. Looks like "## Section N\n\n" with nothing after.
    while out.ends_with("\n\n") {
        let tail_start = out[..out.len() - 2].rfind("\n\n").map(|i| i + 2).unwrap_or(0);
        let tail = &out[tail_start..out.len() - 2];
        if tail.starts_with("## Section ") {
            out.truncate(tail_start);
        } else {
            break;
        }
    }
    let _ = in_para;
}

fn flush_docx_para(out: &mut String, para: &str, heading: u8, is_list: bool) {
    let trimmed = para.trim();
    if trimmed.is_empty() {
        return;
    }
    if heading >= 1 && heading <= 6 {
        for _ in 0..heading {
            out.push('#');
        }
        out.push(' ');
        // Headings whose entire run is bold or italic come from style
        // mis-use: someone marked the whole heading bold on top of the
        // `Heading1` style. The leading `**` collides with the `#` prefix
        // in CommonMark and is visual noise. Drop it. Partial emphasis
        // ("Section: **required**") is left intact.
        out.push_str(strip_uniform_emphasis(trimmed).as_ref());
    } else {
        if is_list {
            out.push_str("- ");
        }
        out.push_str(trimmed);
    }
    out.push_str("\n\n");
}

/// If `text` is wrapped in a single layer of `**…**`, `***…***`, or `*…*`
/// with no inner emphasis breakouts, return the inner content. Otherwise
/// return the input untouched.
fn strip_uniform_emphasis(text: &str) -> std::borrow::Cow<'_, str> {
    for delim in ["***", "**", "*"] {
        if let Some(inner) = text.strip_prefix(delim).and_then(|s| s.strip_suffix(delim))
            && !inner.contains('*')
        {
            return std::borrow::Cow::Owned(inner.to_string());
        }
    }
    std::borrow::Cow::Borrowed(text)
}

fn heading_from_style(style: &str) -> Option<u8> {
    let lower = style.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("heading") {
        rest.trim().parse::<u8>().ok().filter(|n| (1..=6).contains(n))
    } else if lower == "title" {
        Some(1)
    } else {
        None
    }
}

// ── xlsx ──────────────────────────────────────────────────────────────

fn extract_xlsx<R: Read + Seek>(archive: &mut ZipArchive<R>) -> Result<String, OfficeError> {
    let shared = read_shared_strings(archive);
    let units = xlsx_det::list_units(archive)?;
    let mut out = String::new();
    for handle in &units {
        let (name, part) = match handle {
            UnitHandle::Sheet { name, part, .. } => (name.clone(), part.clone()),
            _ => continue,
        };
        let Some(xml) = read_part(archive, &part)? else {
            continue;
        };
        out.push_str(&format!("## Sheet {}\n\n", md_escape_inline(&name)));
        write_xlsx_sheet(&xml, &shared, &mut out);
        out.push('\n');
    }
    Ok(out.trim_end().to_string() + "\n")
}

/// Walk a worksheet's `<sheetData>` and emit a Markdown table.
///
/// The first row is treated as headers. Empty trailing columns are trimmed.
fn write_xlsx_sheet(xml: &[u8], shared: &[String], out: &mut String) {
    let mut reader = Reader::from_reader(Cursor::new(xml));
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();

    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut current_cell = String::new();
    let mut in_cell = false;
    let mut in_value = false;
    let mut in_inline = false;
    let mut cell_is_shared = false;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match local_name(e.name().as_ref()) {
                b"row" => row.clear(),
                b"c" => {
                    current_cell.clear();
                    in_cell = true;
                    cell_is_shared = attr_value(&e, b"t").as_deref() == Some("s");
                }
                b"v" => in_value = in_cell,
                b"is" => in_inline = in_cell,
                b"t" if in_inline => in_value = true,
                _ => {}
            },
            Ok(Event::End(e)) => match local_name(e.name().as_ref()) {
                b"v" => {
                    in_value = false;
                    if cell_is_shared {
                        if let Ok(idx) = current_cell.trim().parse::<usize>()
                            && let Some(s) = shared.get(idx)
                        {
                            current_cell = s.clone();
                        }
                    }
                }
                b"t" if in_inline => in_value = false,
                b"is" => in_inline = false,
                b"c" => {
                    row.push(std::mem::take(&mut current_cell));
                    in_cell = false;
                    cell_is_shared = false;
                }
                b"row" => {
                    if !row.iter().all(|s| s.trim().is_empty()) {
                        rows.push(std::mem::take(&mut row));
                    }
                    row.clear();
                }
                _ => {}
            },
            Ok(Event::Text(t)) => {
                if in_value
                    && let Ok(s) = t.decode()
                {
                    current_cell.push_str(s.as_ref());
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    if rows.is_empty() {
        out.push_str("_(empty sheet)_\n");
        return;
    }
    let cols = rows.iter().map(|r| r.len()).max().unwrap_or(0);
    let header = &rows[0];
    out.push('|');
    for i in 0..cols {
        let cell = header.get(i).map(String::as_str).unwrap_or("");
        out.push(' ');
        out.push_str(&md_escape_inline(cell));
        out.push_str(" |");
    }
    out.push('\n');
    out.push('|');
    for _ in 0..cols {
        out.push_str(" --- |");
    }
    out.push('\n');
    for row in &rows[1..] {
        out.push('|');
        for i in 0..cols {
            let cell = row.get(i).map(String::as_str).unwrap_or("");
            out.push(' ');
            out.push_str(&md_escape_inline(cell));
            out.push_str(" |");
        }
        out.push('\n');
    }
}

/// Load `xl/sharedStrings.xml` into an indexed Vec. Returns empty Vec if the
/// part is absent (sheets using only inline strings, or zero strings).
fn read_shared_strings<R: Read + Seek>(archive: &mut ZipArchive<R>) -> Vec<String> {
    let Ok(Some(xml)) = read_part(archive, "xl/sharedStrings.xml") else {
        return Vec::new();
    };
    let mut reader = Reader::from_reader(Cursor::new(&xml));
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();
    let mut out = Vec::new();
    let mut in_si = false;
    let mut in_text = false;
    let mut current = String::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match local_name(e.name().as_ref()) {
                b"si" => {
                    in_si = true;
                    current.clear();
                }
                b"t" if in_si => in_text = true,
                _ => {}
            },
            Ok(Event::End(e)) => match local_name(e.name().as_ref()) {
                b"si" => {
                    in_si = false;
                    out.push(std::mem::take(&mut current));
                }
                b"t" => in_text = false,
                _ => {}
            },
            Ok(Event::Text(t)) => {
                if in_text
                    && let Ok(s) = t.decode()
                {
                    current.push_str(s.as_ref());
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

// ── shared helpers ────────────────────────────────────────────────────

/// Bold/italic state currently held open in the paragraph buffer. The push
/// routine flips delimiters only at style boundaries, so consecutive bold
/// runs render as `**a b**` rather than `**a****b**`.
#[derive(Default)]
struct StyleState {
    bold_open: bool,
    italic_open: bool,
}

/// Append a run's text to the paragraph buffer, opening/closing `**` and
/// `*` delimiters only at style transitions.
fn push_run(
    para: &mut String,
    text: &str,
    want_bold: bool,
    want_italic: bool,
    state: &mut StyleState,
) {
    if text.is_empty() {
        return;
    }
    // Close currently-open styles that the new run doesn't want. Italic must
    // close before bold so the resulting Markdown is well-nested
    // (`**…*…*…**`, not `**…*…**…*`). CommonMark requires the closing
    // delimiter to not be preceded by whitespace, so if a trailing space is
    // present we float it past the delimiter.
    if state.italic_open && !want_italic {
        close_delim(para, "*");
        state.italic_open = false;
    }
    if state.bold_open && !want_bold {
        close_delim(para, "**");
        state.bold_open = false;
    }
    // Open styles that the new run wants but aren't yet open. Bold first for
    // the symmetric reason.
    if want_bold && !state.bold_open {
        para.push_str("**");
        state.bold_open = true;
    }
    if want_italic && !state.italic_open {
        para.push('*');
        state.italic_open = true;
    }
    para.push_str(text);
}

/// Emit closing delimiters for any styles still open at paragraph end.
fn close_styles(para: &mut String, state: &mut StyleState) {
    if state.italic_open {
        close_delim(para, "*");
        state.italic_open = false;
    }
    if state.bold_open {
        close_delim(para, "**");
        state.bold_open = false;
    }
}

/// Push the closing delimiter, floating any trailing whitespace past it so
/// the resulting Markdown parses as bold/italic (CommonMark forbids a closing
/// delimiter that is immediately preceded by whitespace).
fn close_delim(para: &mut String, delim: &str) {
    let mut trailing = String::new();
    while para.ends_with(' ') || para.ends_with('\t') {
        trailing.insert(0, para.pop().unwrap());
    }
    para.push_str(delim);
    para.push_str(&trailing);
}

fn attr_value(e: &BytesStart<'_>, key: &[u8]) -> Option<String> {
    for attr in e.attributes().flatten() {
        // Match on local name so `w:val` and bare `val` both work.
        if local_name(attr.key.as_ref()) == key {
            return std::str::from_utf8(&attr.value).ok().map(str::to_owned);
        }
    }
    None
}

fn attr_truthy(e: &BytesStart<'_>, key: &[u8]) -> bool {
    match attr_value(e, key).as_deref() {
        Some("1") | Some("true") | Some("True") => true,
        _ => false,
    }
}

fn attr_is_false(e: &BytesStart<'_>) -> bool {
    matches!(attr_value(e, b"val").as_deref(), Some("0") | Some("false"))
}

/// Escape characters that would break Markdown inline rendering / tables.
fn md_escape_inline(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '|' => out.push_str("\\|"),
            '`' => out.push_str("\\`"),
            '\n' | '\r' => out.push(' '),
            c => out.push(c),
        }
    }
    out
}
