//! Public types: classification, configuration, and per-unit OCR identifiers.

/// The flavour of OOXML document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OfficeFormat {
    Docx,
    Pptx,
    Xlsx,
}

/// High-level classification of a document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OfficeType {
    /// Every (or almost every) unit has extractable text.
    TextBased,
    /// No extractable text anywhere — looks like a Scanned-in-Office wrapper.
    Scanned,
    /// Mostly images / OLE / ink with very little real text.
    ImageBased,
    /// Some units have text, others need OCR.
    Mixed,
}

/// Identifier for a unit (slide / sheet / docx section) that needs OCR.
///
/// Mirrors pdf-inspector's `pages_needing_ocr: Vec<u32>` but is richer to
/// account for the fact that OOXML units are heterogeneous across formats.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OcrUnit {
    /// 1-indexed slide number (pptx).
    Slide(u32),
    /// Sheet display name (xlsx).
    Sheet(String),
    /// 1-indexed section number (docx, split by `<w:sectPr>`).
    Section(u32),
    /// An embedded PDF was found at this part path. v1 only flags presence;
    /// callers can route the part through `pdf-inspector` themselves.
    EmbeddedPdf { part: String },
    /// A specific image inside a docx, located by its archive path.
    ///
    /// Docx has no notion of "page" in the file format — pagination is
    /// computed by Word's layout engine at render time, not stored in the
    /// XML. So instead of a synthesized page number we surface what *is*
    /// in the file: the actual `word/media/*.png` (or `.jpg`/`.jpeg`/`.gif`)
    /// path the caller can extract from the ZIP directly.
    ///
    /// - `after_paragraph` is the 1-indexed paragraph the image follows
    ///   inside `word/document.xml` (zero means the image precedes all
    ///   paragraphs — rare, e.g. body-anchored figures).
    /// - `page_hint` is the 1-indexed page Word last laid out the image on,
    ///   extracted from `<w:lastRenderedPageBreak/>` markers. `None` when
    ///   the docx was saved without layout info (Pages export, Google Docs
    ///   download, programmatic generation, etc.).
    DocxImage {
        media: String,
        after_paragraph: u32,
        page_hint: Option<u32>,
    },
}

impl OcrUnit {
    /// Numeric page-equivalent for unit identifiers that have one.
    ///
    /// Returns `Some(n)` for [`OcrUnit::Slide`] and [`OcrUnit::Section`] —
    /// the two variants whose 1-indexed number maps cleanly onto a page-like
    /// position. Returns `None` for [`OcrUnit::Sheet`] (which is keyed by
    /// display name) and [`OcrUnit::EmbeddedPdf`] (keyed by part path).
    ///
    /// Use this in pipelines that want a `Vec<u32>` of OCR pages identical
    /// in shape to pdf-inspector's `pages_needing_ocr`.
    pub fn as_page_number(&self) -> Option<u32> {
        match self {
            OcrUnit::Slide(n) | OcrUnit::Section(n) => Some(*n),
            OcrUnit::DocxImage { page_hint, .. } => *page_hint,
            OcrUnit::Sheet(_) | OcrUnit::EmbeddedPdf { .. } => None,
        }
    }
}

/// Strategy for which units to scan during detection. Same semantics as
/// pdf-inspector's `ScanStrategy`.
#[derive(Debug, Clone)]
pub enum ScanStrategy {
    /// Scan every unit. Most accurate, slowest on huge docs.
    Full,
    /// Scan units in order, stop at the first non-text unit. Best for routing
    /// pure-text docs to fast extraction.
    EarlyExit,
    /// Sample at most N evenly distributed units (first, last, middle).
    Sample(u32),
    /// Only scan these specific 1-indexed unit numbers.
    Units(Vec<u32>),
}

/// Detection configuration.
#[derive(Debug, Clone)]
pub struct DetectionConfig {
    pub strategy: ScanStrategy,
    /// Minimum number of text runs (`<w:t>` / `<a:t>` / sharedString refs)
    /// for a unit to be considered as having "real" text.
    pub min_text_runs_per_unit: u32,
    /// Ratio of text-bearing units required for a `TextBased` verdict.
    pub text_unit_ratio_threshold: f32,
    /// A single image whose extent covers this fraction of the unit area is
    /// considered a "template image" (scan wrapped in an Office shell).
    pub image_dominance_threshold: f32,
    /// A single image whose extent covers this fraction of the unit area is
    /// considered a "significant figure" — large enough that the caller will
    /// usually want to OCR its content (screenshot, diagram, chart). Set to
    /// `1.0` to disable significant-figure detection entirely.
    pub significant_image_threshold: f32,
    /// Newspaper-style detection: units with more than this many runs and
    /// more than this many font changes are treated as dense styled layout.
    pub newspaper_min_runs: u32,
    pub newspaper_min_font_changes: u32,
}

impl Default for DetectionConfig {
    fn default() -> Self {
        Self {
            // Same default as pdf-inspector — first/last/middle bias avoids the
            // image-cover trap (annual reports, decks with title-image slide 1).
            strategy: ScanStrategy::Sample(8),
            min_text_runs_per_unit: 3,
            text_unit_ratio_threshold: 0.6,
            image_dominance_threshold: 0.5,
            // 15% of the page area is roughly a half-column screenshot or a
            // typical chart — small enough to skip decorative inline icons,
            // large enough to catch real figures.
            significant_image_threshold: 0.15,
            newspaper_min_runs: 1500,
            newspaper_min_font_changes: 50,
        }
    }
}

/// Result of a detection run.
#[derive(Debug)]
pub struct OfficeTypeResult {
    pub format: OfficeFormat,
    pub office_type: OfficeType,
    /// Total number of units (slides / sheets / docx sections) in the doc.
    pub unit_count: u32,
    /// How many of those units were actually sampled.
    pub units_sampled: u32,
    /// How many sampled units had enough text to count as text-bearing.
    pub units_with_text: u32,
    /// How many sampled units contain at least one image. Useful diagnostic
    /// even for `TextBased` documents — the text is extractable but the caller
    /// may still want to OCR or extract the figures separately.
    pub units_with_images: u32,
    /// Total image references across sampled units (raster pictures, headers,
    /// footers and drawing parts when applicable).
    pub images_detected: u32,
    /// At least one sampled unit contains an image whose extent exceeds
    /// `DetectionConfig::significant_image_threshold`. Set independently of
    /// `ocr_recommended`: a `TextBased` document with a significant figure
    /// extracts its prose fine but the figure may still hold OCR-worthy text.
    pub has_significant_images: bool,
    /// Confidence score in `[0.0, 1.0]`.
    pub confidence: f32,
    /// Title from core properties, if present.
    pub title: Option<String>,
    /// Whether OCR is recommended for better extraction.
    pub ocr_recommended: bool,
    /// Specific units that need OCR. Empty for `TextBased`. All units for
    /// `Scanned`/`ImageBased`. Filtered for `Mixed`.
    pub units_needing_ocr: Vec<OcrUnit>,
}

/// Convenience accessors that mirror pdf-inspector's vocabulary so a single
/// ingestion pipeline can consume both result types without per-format branches
/// in callsite code.
///
/// These don't introduce new information — they're zero-cost re-projections
/// of fields already exposed publicly. Sheet and embedded-PDF entries cannot
/// project onto an integer page number; [`Self::pages_needing_ocr`] drops them
/// silently, and callers that need the full picture should still read
/// [`Self::units_needing_ocr`].
impl OfficeTypeResult {
    /// Total unit count. Alias of [`Self::unit_count`] under pdf-inspector's
    /// `page_count` vocabulary.
    #[inline]
    pub fn page_count(&self) -> u32 {
        self.unit_count
    }

    /// Number of sampled units. Alias of [`Self::units_sampled`].
    #[inline]
    pub fn pages_sampled(&self) -> u32 {
        self.units_sampled
    }

    /// Number of sampled units with text. Alias of [`Self::units_with_text`].
    #[inline]
    pub fn pages_with_text(&self) -> u32 {
        self.units_with_text
    }

    /// 1-indexed page-equivalent numbers of units flagged for OCR, in the same
    /// shape as pdf-inspector's `pages_needing_ocr: Vec<u32>`.
    ///
    /// Slide and Section entries yield their number directly. Sheet entries
    /// (xlsx — keyed by display name) and EmbeddedPdf entries (keyed by part
    /// path) are dropped, since neither has a page-number equivalent. If you
    /// need a full picture across formats, use [`Self::units_needing_ocr`]
    /// instead.
    pub fn pages_needing_ocr(&self) -> Vec<u32> {
        self.units_needing_ocr
            .iter()
            .filter_map(OcrUnit::as_page_number)
            .collect()
    }
}
