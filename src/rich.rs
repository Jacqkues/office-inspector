//! High-fidelity Markdown extraction via [`undoc`](https://crates.io/crates/undoc).
//!
//! This module is compiled only with the `rich-extract` feature. It wraps
//! `undoc::parse_file` + `undoc::render::to_markdown` and adapts the error
//! types so callers stay on `OfficeError`.
//!
//! Use when our built-in [`crate::extract_markdown`] misses things you care
//! about — typically:
//!
//! - Headings detected by font size/bold rather than `<w:pStyle>`
//! - Docx tables (we only render xlsx tables)
//! - Hyperlinks resolved through `_rels`
//! - Properly nested lists with `1.` / `a.` numbering from `numbering.xml`
//! - Footnotes, endnotes, headers/footers
//! - Tracked changes
//!
//! Bring it in at the call site, keep the lean extractor for fast paths
//! (inspection-only ingestion, simple decks, etc.).

use std::fs;
use std::path::Path;

use crate::cleanup::{self, CleanupPreset};
use crate::error::OfficeError;

/// Extract the document body as Markdown using undoc's full parser.
///
/// Roughly 10–20× slower than [`crate::extract_markdown`] in exchange for
/// significantly higher output fidelity.
pub fn extract_markdown_rich<P: AsRef<Path>>(path: P) -> Result<String, OfficeError> {
    let opts = undoc::render::RenderOptions::default();
    let md = undoc::to_markdown_with_options(path.as_ref(), &opts)?;
    Ok(md)
}

/// In-memory variant. undoc has no buffer-based `parse_bytes` for every
/// format, so we stage the bytes into a tempfile-shaped path and delegate.
/// Returns the parsed Markdown string.
pub fn extract_markdown_rich_mem(buffer: &[u8]) -> Result<String, OfficeError> {
    let doc = undoc::parse_bytes(buffer)?;
    let opts = undoc::render::RenderOptions::default();
    let md = undoc::render::to_markdown(&doc, &opts)?;
    Ok(md)
}

/// Rich extraction + cleanup. Equivalent to:
///
/// ```ignore
/// cleanup::clean(&extract_markdown_rich(path)?, preset)
/// ```
///
/// but kept as a convenience because this is the common pipeline shape.
pub fn extract_markdown_rich_with_cleanup<P: AsRef<Path>>(
    path: P,
    preset: CleanupPreset,
) -> Result<String, OfficeError> {
    let raw = extract_markdown_rich(path)?;
    Ok(cleanup::clean(&raw, preset))
}

/// In-memory variant of [`extract_markdown_rich_with_cleanup`].
pub fn extract_markdown_rich_mem_with_cleanup(
    buffer: &[u8],
    preset: CleanupPreset,
) -> Result<String, OfficeError> {
    let raw = extract_markdown_rich_mem(buffer)?;
    Ok(cleanup::clean(&raw, preset))
}

/// Best-effort dispatcher: if `path` looks like a regular file we use the
/// disk path entry point; otherwise we fall back to reading the bytes and
/// using the in-memory variant. Lets callers stay agnostic about which
/// undoc entry point fits the situation.
#[allow(dead_code)]
fn read_bytes_or_pass_path(path: &Path) -> Result<Vec<u8>, OfficeError> {
    Ok(fs::read(path)?)
}
