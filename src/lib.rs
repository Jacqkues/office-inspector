//! Fast Office document inspector.
//!
//! Classifies docx/pptx/xlsx files as [`OfficeType::TextBased`],
//! [`OfficeType::Scanned`], [`OfficeType::ImageBased`], or
//! [`OfficeType::Mixed`] and lists which units (slides, sheets, sections)
//! need OCR for full extraction.
//!
//! The detection strategy mirrors `firecrawl/pdf-inspector`: stream-scan the
//! content (OOXML parts here, content streams there), accumulate a handful of
//! per-unit signals, then run a classification cascade. No DOM, no heavy
//! OOXML object model, no external services.
//!
//! ```no_run
//! use office_inspector::inspect_office;
//!
//! let result = inspect_office("deck.pptx").unwrap();
//! if result.ocr_recommended {
//!     eprintln!("{} units need OCR", result.units_needing_ocr.len());
//! }
//! ```

pub mod cleanup;
mod detector;
mod error;
mod extract;
mod ooxml;
#[cfg(feature = "rich-extract")]
mod rich;
mod scan;
mod types;

use std::fs;
use std::io::Cursor;
use std::path::Path;

pub use cleanup::{CleanupOptions, CleanupPreset};
pub use error::OfficeError;
pub use extract::{
    extract_markdown, extract_markdown_mem, extract_markdown_mem_with_cleanup,
    extract_markdown_with_cleanup,
};
#[cfg(feature = "rich-extract")]
pub use rich::{
    extract_markdown_rich, extract_markdown_rich_mem, extract_markdown_rich_mem_with_cleanup,
    extract_markdown_rich_with_cleanup,
};
pub use types::{
    DetectionConfig, OcrUnit, OfficeFormat, OfficeType, OfficeTypeResult, ScanStrategy,
};

/// Inspect an Office document on disk with default configuration.
pub fn inspect_office<P: AsRef<Path>>(path: P) -> Result<OfficeTypeResult, OfficeError> {
    inspect_office_with_config(path, DetectionConfig::default())
}

/// Inspect an Office document on disk with a custom configuration.
pub fn inspect_office_with_config<P: AsRef<Path>>(
    path: P,
    config: DetectionConfig,
) -> Result<OfficeTypeResult, OfficeError> {
    let bytes = fs::read(path.as_ref())?;
    inspect_office_mem_with_config(&bytes, config)
}

/// Inspect an Office document already loaded into memory.
pub fn inspect_office_mem(buffer: &[u8]) -> Result<OfficeTypeResult, OfficeError> {
    inspect_office_mem_with_config(buffer, DetectionConfig::default())
}

/// Inspect an Office document already loaded into memory, custom config.
pub fn inspect_office_mem_with_config(
    buffer: &[u8],
    config: DetectionConfig,
) -> Result<OfficeTypeResult, OfficeError> {
    let cursor = Cursor::new(buffer);
    let mut archive = zip::ZipArchive::new(cursor)?;
    let format = ooxml::detect_format(&mut archive)?;
    detector::run(&mut archive, format, &config)
}
