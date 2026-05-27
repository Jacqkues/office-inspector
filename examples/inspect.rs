//! CLI example: inspect one Office file and pretty-print the verdict.
//!
//! Run with:
//!
//! ```sh
//! cargo run --example inspect -- path/to/file.pptx
//! cargo run --example inspect -- path/to/file.docx --strategy full
//! cargo run --example inspect -- path/to/file.xlsx --json
//! cargo run --example inspect -- path/to/file.pptx --markdown
//! ```

use std::env;
use std::process::ExitCode;

use office_inspector::{
    CleanupPreset, DetectionConfig, OcrUnit, OfficeError, OfficeFormat, OfficeType,
    OfficeTypeResult, ScanStrategy, extract_markdown, extract_markdown_with_cleanup,
    inspect_office_with_config,
};

#[cfg(feature = "rich-extract")]
use office_inspector::{extract_markdown_rich, extract_markdown_rich_with_cleanup};

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || args.iter().any(|a| a == "-h" || a == "--help") {
        print_usage();
        return ExitCode::from(if args.is_empty() { 2 } else { 0 });
    }

    let mut path: Option<String> = None;
    let mut config = DetectionConfig::default();
    let mut format = OutputFormat::Pretty;
    let mut cleanup: Option<CleanupPreset> = None;
    let mut rich = false;
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--strategy" => {
                let value = iter.next().unwrap_or_default();
                config.strategy = match value.as_str() {
                    "full" => ScanStrategy::Full,
                    "early" => ScanStrategy::EarlyExit,
                    s if s.starts_with("sample:") => {
                        let n: u32 = s["sample:".len()..].parse().unwrap_or(8);
                        ScanStrategy::Sample(n)
                    }
                    other => {
                        eprintln!("unknown strategy: {other}");
                        return ExitCode::from(2);
                    }
                };
            }
            "--json" => format = OutputFormat::Json,
            "--markdown" | "--md" => format = OutputFormat::Markdown,
            "--rich" => rich = true,
            "--cleanup" => {
                let v = iter.next().unwrap_or_default();
                cleanup = match v.as_str() {
                    "minimal" => Some(CleanupPreset::Minimal),
                    "standard" | "default" => Some(CleanupPreset::Standard),
                    "aggressive" => Some(CleanupPreset::Aggressive),
                    other => {
                        eprintln!("unknown cleanup preset: {other}");
                        return ExitCode::from(2);
                    }
                };
            }
            other if path.is_none() => path = Some(other.to_string()),
            other => {
                eprintln!("unexpected argument: {other}");
                print_usage();
                return ExitCode::from(2);
            }
        }
    }

    let Some(path) = path else {
        print_usage();
        return ExitCode::from(2);
    };

    // Markdown mode dumps the actual document content; the verdict modes
    // (Pretty/Json) run inspection. They use different code paths so we
    // dispatch here rather than always running inspection.
    if matches!(format, OutputFormat::Markdown) {
        let result = if rich {
            extract_rich(&path, cleanup)
        } else {
            match cleanup {
                Some(preset) => extract_markdown_with_cleanup(&path, preset),
                None => extract_markdown(&path),
            }
        };
        return match result {
            Ok(md) => {
                print!("{md}");
                if !md.ends_with('\n') {
                    println!();
                }
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("error extracting {path}: {}", explain(&err));
                ExitCode::from(1)
            }
        };
    }

    match inspect_office_with_config(&path, config) {
        Ok(result) => {
            match format {
                OutputFormat::Pretty => print_pretty(&path, &result),
                OutputFormat::Json => println!("{}", to_json(&result)),
                OutputFormat::Markdown => unreachable!("handled above"),
            }
            // Exit non-zero when OCR is needed, so the example can be wired
            // into a shell pipeline (`if ! office-inspector deck.pptx; then ocr ...`).
            if result.ocr_recommended {
                ExitCode::from(10)
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(err) => {
            eprintln!("error inspecting {path}: {}", explain(&err));
            ExitCode::from(1)
        }
    }
}

enum OutputFormat {
    Pretty,
    Json,
    Markdown,
}

/// Dispatch to the rich extractor when the `rich-extract` feature is built in,
/// otherwise return a helpful error so users know they need to opt in.
#[cfg(feature = "rich-extract")]
fn extract_rich(path: &str, cleanup: Option<CleanupPreset>) -> Result<String, OfficeError> {
    match cleanup {
        Some(p) => extract_markdown_rich_with_cleanup(path, p),
        None => extract_markdown_rich(path),
    }
}

#[cfg(not(feature = "rich-extract"))]
fn extract_rich(_: &str, _: Option<CleanupPreset>) -> Result<String, OfficeError> {
    Err(OfficeError::RichExtract(
        "office-inspector was built without the 'rich-extract' feature. \
         Rebuild with: cargo run --example inspect --features rich-extract -- ..."
            .into(),
    ))
}

fn print_usage() {
    eprintln!(
        "usage: cargo run --example inspect [--features rich-extract] \\
       -- <file.docx|.pptx|.xlsx> \\
          [--strategy full|early|sample:N] [--json|--markdown] \\
          [--cleanup minimal|standard|aggressive] [--rich]\n\n\
       --rich uses undoc for high-fidelity parsing (requires rich-extract feature)."
    );
}

fn print_pretty(path: &str, r: &OfficeTypeResult) {
    let fmt = match r.format {
        OfficeFormat::Docx => "docx",
        OfficeFormat::Pptx => "pptx",
        OfficeFormat::Xlsx => "xlsx",
    };
    let verdict = match r.office_type {
        OfficeType::TextBased => "TextBased",
        OfficeType::Scanned => "Scanned",
        OfficeType::ImageBased => "ImageBased",
        OfficeType::Mixed => "Mixed",
    };
    println!("{path}");
    println!("  format          : {fmt}");
    println!("  classification  : {verdict}");
    println!("  confidence      : {:.2}", r.confidence);
    println!(
        "  units           : {} total, {} sampled, {} with text",
        r.unit_count, r.units_sampled, r.units_with_text
    );
    if r.images_detected > 0 {
        println!(
            "  images          : {} (on {} unit{}{})",
            r.images_detected,
            r.units_with_images,
            if r.units_with_images == 1 { "" } else { "s" },
            if r.has_significant_images {
                ", at least one significant"
            } else {
                ""
            }
        );
    }
    if let Some(t) = &r.title {
        println!("  title           : {t}");
    }
    println!("  ocr recommended : {}", r.ocr_recommended);
    if r.units_needing_ocr.is_empty() {
        println!("  units → ocr     : (none)");
    } else {
        println!("  units → ocr     :");
        for u in &r.units_needing_ocr {
            match u {
                OcrUnit::Slide(n) => println!("    - slide {n}"),
                OcrUnit::Sheet(name) => println!("    - sheet {name:?}"),
                OcrUnit::Section(n) => println!("    - section {n}"),
                OcrUnit::EmbeddedPdf { part } => println!("    - embedded pdf @ {part}"),
                OcrUnit::DocxImage {
                    media,
                    after_paragraph,
                    page_hint,
                } => {
                    let page = page_hint
                        .map(|p| format!(" page≈{p}"))
                        .unwrap_or_default();
                    println!("    - image {media} (after ¶{after_paragraph}{page})");
                }
            }
        }
    }
}

/// Minimal hand-rolled JSON emitter to keep the example dep-free.
fn to_json(r: &OfficeTypeResult) -> String {
    let mut s = String::new();
    s.push('{');
    s.push_str(&format!("\"format\":\"{}\",", match r.format {
        OfficeFormat::Docx => "docx",
        OfficeFormat::Pptx => "pptx",
        OfficeFormat::Xlsx => "xlsx",
    }));
    s.push_str(&format!("\"classification\":\"{}\",", match r.office_type {
        OfficeType::TextBased => "TextBased",
        OfficeType::Scanned => "Scanned",
        OfficeType::ImageBased => "ImageBased",
        OfficeType::Mixed => "Mixed",
    }));
    s.push_str(&format!("\"confidence\":{:.3},", r.confidence));
    s.push_str(&format!("\"unit_count\":{},", r.unit_count));
    s.push_str(&format!("\"units_sampled\":{},", r.units_sampled));
    s.push_str(&format!("\"units_with_text\":{},", r.units_with_text));
    s.push_str(&format!("\"units_with_images\":{},", r.units_with_images));
    s.push_str(&format!("\"images_detected\":{},", r.images_detected));
    s.push_str(&format!(
        "\"has_significant_images\":{},",
        r.has_significant_images
    ));
    s.push_str(&format!("\"ocr_recommended\":{},", r.ocr_recommended));
    if let Some(t) = &r.title {
        s.push_str(&format!("\"title\":{},", json_string(t)));
    }
    s.push_str("\"units_needing_ocr\":[");
    for (i, u) in r.units_needing_ocr.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        match u {
            OcrUnit::Slide(n) => s.push_str(&format!("{{\"slide\":{n}}}")),
            OcrUnit::Sheet(name) => {
                s.push_str(&format!("{{\"sheet\":{}}}", json_string(name)));
            }
            OcrUnit::Section(n) => s.push_str(&format!("{{\"section\":{n}}}")),
            OcrUnit::EmbeddedPdf { part } => {
                s.push_str(&format!("{{\"embedded_pdf\":{}}}", json_string(part)));
            }
            OcrUnit::DocxImage {
                media,
                after_paragraph,
                page_hint,
            } => {
                let page_field = match page_hint {
                    Some(p) => format!(",\"page_hint\":{p}"),
                    None => ",\"page_hint\":null".to_string(),
                };
                s.push_str(&format!(
                    "{{\"docx_image\":{},\"after_paragraph\":{}{}}}",
                    json_string(media),
                    after_paragraph,
                    page_field
                ));
            }
        }
    }
    s.push_str("]}");
    s
}

fn json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn explain(err: &OfficeError) -> String {
    match err {
        OfficeError::NotOoxml => {
            "file is not a valid OOXML zip (no [Content_Types].xml)".into()
        }
        OfficeError::UnsupportedFormat => {
            "OOXML zip found but no docx/pptx/xlsx root part".into()
        }
        other => other.to_string(),
    }
}
