use thiserror::Error;

#[derive(Debug, Error)]
pub enum OfficeError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("zip error: {0}")]
    Zip(#[from] zip::result::ZipError),

    #[error("xml parse error: {0}")]
    Xml(String),

    #[error("file does not look like an OOXML document (no recognized root part)")]
    NotOoxml,

    #[error("unsupported OOXML flavour (only docx/pptx/xlsx are supported)")]
    UnsupportedFormat,

    #[error("malformed OOXML document: {0}")]
    Malformed(String),

    /// Failure inside the `undoc`-backed rich extractor.
    /// Only produced when the `rich-extract` feature is enabled.
    #[error("rich extraction failed: {0}")]
    RichExtract(String),
}

#[cfg(feature = "rich-extract")]
impl From<undoc::Error> for OfficeError {
    fn from(value: undoc::Error) -> Self {
        // undoc's I/O and Zip variants map cleanly onto ours; the rest are
        // domain-specific to its parser, so we stringify into RichExtract.
        match value {
            undoc::Error::Io(e) => OfficeError::Io(e),
            other => OfficeError::RichExtract(other.to_string()),
        }
    }
}

impl From<quick_xml::Error> for OfficeError {
    fn from(value: quick_xml::Error) -> Self {
        OfficeError::Xml(value.to_string())
    }
}
