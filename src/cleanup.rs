//! Text cleanup and normalization for LLM-ready output.
//!
//! Ported from [iyulab/undoc](https://github.com/iyulab/undoc) — the cleanup
//! presets, mojibake patterns and structural-line filters are theirs;
//! credit due. We strip everything except the parts that fit our scope and
//! re-implement on owned `String` so the dependency surface stays minimal
//! (just `unicode-normalization`).
//!
//! Three presets, chosen by a single enum value:
//!
//! - [`CleanupPreset::Minimal`] — NFC + collapse runs of whitespace. Safe for
//!   any downstream consumer.
//! - [`CleanupPreset::Standard`] — minimal + standardise punctuation
//!   (smart quotes → ASCII, fancy dashes → `-`, unicode bullets → `•`) +
//!   strip TOC / page-number / copyright lines.
//! - [`CleanupPreset::Aggressive`] — standard + strip Private Use Area
//!   characters, flag mojibake, filter structural single-glyph lines.
//!   Recommended for LLM training corpora.

use unicode_normalization::UnicodeNormalization;

/// Cleanup intensity. Stronger presets include everything from weaker ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanupPreset {
    /// NFC normalisation + collapse repeated whitespace.
    Minimal,
    /// Minimal + standardise punctuation + strip TOC / page-number / footer lines.
    Standard,
    /// Standard + strip Private Use Area chars + flag mojibake + filter
    /// single-glyph structural lines.
    Aggressive,
}

/// Fine-grained options. Use [`CleanupOptions::from_preset`] for the common
/// case; tweak fields individually when you need something in between.
#[derive(Debug, Clone, Default)]
pub struct CleanupOptions {
    /// NFC + standardise quotes, dashes, bullets, spaces; remove zero-width chars.
    pub normalize_strings: bool,
    /// Drop page-number / running-footer / TOC-dot-leader / "Table of contents" lines.
    pub clean_lines: bool,
    /// Drop solitary-glyph lines (`---`, `***`, `===`).
    pub filter_structure: bool,
    /// Trim trailing whitespace per line, collapse spaces, trim ends.
    pub final_normalize: bool,
    /// Remove Private Use Area codepoints (font icons rendered as glyphs).
    pub remove_pua: bool,
    /// Preserve YAML frontmatter (`---\n…\n---`) intact during line cleaning.
    pub preserve_frontmatter: bool,
}

impl CleanupOptions {
    /// Resolve a preset to its option set.
    pub fn from_preset(preset: CleanupPreset) -> Self {
        match preset {
            CleanupPreset::Minimal => Self {
                normalize_strings: true,
                final_normalize: true,
                ..Default::default()
            },
            CleanupPreset::Standard => Self {
                normalize_strings: true,
                clean_lines: true,
                final_normalize: true,
                preserve_frontmatter: true,
                ..Default::default()
            },
            CleanupPreset::Aggressive => Self {
                normalize_strings: true,
                clean_lines: true,
                filter_structure: true,
                final_normalize: true,
                remove_pua: true,
                preserve_frontmatter: true,
            },
        }
    }
}

/// Apply a cleanup preset to a piece of text. Returns a fresh `String`.
pub fn clean(text: &str, preset: CleanupPreset) -> String {
    clean_with_options(text, &CleanupOptions::from_preset(preset))
}

/// Apply explicit cleanup options. The order of operations matters: NFC must
/// come first, structural filtering must precede final whitespace
/// normalisation.
pub fn clean_with_options(text: &str, opts: &CleanupOptions) -> String {
    let mut s = text.to_string();
    if opts.normalize_strings {
        s = normalize_unicode(&s);
    }
    if opts.remove_pua {
        s = remove_pua(&s);
    }
    if opts.clean_lines {
        s = clean_lines(&s, opts.preserve_frontmatter);
    }
    if opts.filter_structure {
        s = filter_structural_lines(&s);
    }
    if opts.final_normalize {
        s = final_normalize(&s);
    }
    s
}

/// Detect potential mojibake patterns (UTF-8 read as Windows-1252, common
/// French/German accents). Returns `(line_number, description)` tuples so a
/// caller can warn without modifying the text. Mojibake detection is
/// intentionally non-destructive: any "fix" would risk corrupting valid text.
pub fn detect_mojibake(text: &str) -> Vec<(usize, &'static str)> {
    // Each pattern is the byte-equivalent of a real character mis-decoded.
    // `\u{00E2}\u{20AC}\u{201C}` = the three Latin-1 codepoints you get when
    // a UTF-8 em-dash (`—`, three bytes 0xE2 0x80 0x94) is decoded as cp1252.
    const PATTERNS: &[(&str, &str)] = &[
        ("\u{00E2}\u{20AC}\u{201C}", "em-dash mojibake"),
        ("\u{00E2}\u{20AC}\u{2122}", "apostrophe mojibake"),
        ("\u{00E2}\u{20AC}\u{0153}", "left quote mojibake"),
        ("\u{00C3}\u{00A9}", "é mojibake"),
        ("\u{00C3}\u{00A8}", "è mojibake"),
        ("\u{00C3}\u{00A0}", "à mojibake"),
        ("\u{00C3}\u{00A2}", "â mojibake"),
        ("\u{00C2}\u{00A0}", "non-breaking-space mojibake"),
        ("\u{00C3}\u{00A7}", "ç mojibake"),
    ];
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        for (pat, desc) in PATTERNS {
            if line.contains(pat) {
                out.push((i + 1, *desc));
            }
        }
    }
    out
}

// ── internals ─────────────────────────────────────────────────────────

fn normalize_unicode(text: &str) -> String {
    let nfc: String = text.nfc().collect();
    nfc
        // Various unicode bullets → ASCII bullet.
        .replace(
            ['•', '◦', '▪', '▫', '●', '○', '■', '□'],
            "•",
        )
        // En-dash, em-dash, minus sign, figure dash → ASCII hyphen.
        .replace(
            ['\u{2013}', '\u{2014}', '\u{2212}', '\u{2012}'],
            "-",
        )
        // Curly single quotes → straight apostrophe.
        .replace(['\u{2018}', '\u{2019}'], "'")
        // Curly double quotes + guillemets → straight ASCII double quote.
        .replace(
            ['\u{201C}', '\u{201D}', '\u{201E}', '\u{00AB}', '\u{00BB}'],
            "\"",
        )
        // Fancy spaces (NBSP, en/em/thin/hair, narrow no-break) → regular space.
        .replace(
            [
                '\u{00A0}', '\u{2002}', '\u{2003}', '\u{2009}', '\u{200A}', '\u{202F}',
            ],
            " ",
        )
        // Zero-width chars (ZWSP, ZWNJ, ZWJ, BOM) → removed.
        .replace(['\u{200B}', '\u{200C}', '\u{200D}', '\u{FEFF}'], "")
}

fn remove_pua(text: &str) -> String {
    text.chars()
        .filter(|c| {
            let code = *c as u32;
            !((0xE000..=0xF8FF).contains(&code)
                || (0xF0000..=0xFFFFD).contains(&code)
                || (0x100000..=0x10FFFD).contains(&code))
        })
        .collect()
}

fn clean_lines(text: &str, preserve_frontmatter: bool) -> String {
    let mut out = Vec::new();
    let mut in_frontmatter = false;
    for (i, line) in text.lines().enumerate() {
        if preserve_frontmatter {
            if i == 0 && line.trim() == "---" {
                in_frontmatter = true;
                out.push(line);
                continue;
            }
            if in_frontmatter {
                out.push(line);
                if line.trim() == "---" {
                    in_frontmatter = false;
                }
                continue;
            }
        }
        if should_skip_line(line) {
            continue;
        }
        out.push(line);
    }
    out.join("\n")
}

fn should_skip_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    is_page_number(trimmed) || is_header_footer(trimmed) || is_toc_marker(trimmed)
}

fn is_page_number(line: &str) -> bool {
    for prefix in ["Page ", "page ", "- ", "— "] {
        if let Some(rest) = line.strip_prefix(prefix)
            && rest.trim().chars().all(|c| c.is_ascii_digit())
        {
            return true;
        }
        if let Some(rest) = line.strip_suffix(prefix.trim())
            && rest.trim().chars().all(|c| c.is_ascii_digit())
        {
            return true;
        }
    }
    // Lone number ≤ 5 chars (heuristic page number).
    line.len() <= 5 && !line.is_empty() && line.chars().all(|c| c.is_ascii_digit())
}

fn is_header_footer(line: &str) -> bool {
    let lower = line.to_lowercase();
    const FOOTERS: &[&str] = &[
        "all rights reserved",
        "confidential",
        "proprietary",
        "copyright ©",
        "copyright (c)",
        "© ",
        "(c) ",
    ];
    FOOTERS.iter().any(|p| lower.contains(p))
}

fn is_toc_marker(line: &str) -> bool {
    let lower = line.to_lowercase();
    if line.contains("...") || line.contains('\u{2026}') {
        let dot_count = line.chars().filter(|c| *c == '.').count();
        if dot_count > 3 {
            return true;
        }
    }
    lower == "table of contents" || lower == "contents"
}

fn filter_structural_lines(text: &str) -> String {
    let kept: Vec<&str> = text
        .lines()
        .filter(|line| {
            let trimmed = line.trim();
            // Drop solitary-glyph lines like a stray `*` or `|` left over
            // from broken table rendering.
            if trimmed.len() != 1 {
                return true;
            }
            !trimmed
                .chars()
                .next()
                .is_some_and(|c| matches!(c, '|' | '-' | '_' | '=' | '*' | '#' | '~'))
        })
        .collect();
    collapse_blank_lines(&kept.join("\n"))
}

/// Collapse 3+ consecutive newlines into a single blank line. Per CommonMark
/// two blank lines render the same as one, so this is lossless.
pub fn collapse_blank_lines(text: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut prev_blank = false;
    for line in text.lines() {
        let is_blank = line.trim().is_empty();
        if is_blank && prev_blank {
            continue;
        }
        out.push(line);
        prev_blank = is_blank;
    }
    out.join("\n")
}

fn final_normalize(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines() {
        let mut line_out = String::new();
        let mut prev_space = false;
        for c in line.chars() {
            if c.is_whitespace() {
                if !prev_space {
                    line_out.push(' ');
                    prev_space = true;
                }
            } else {
                line_out.push(c);
                prev_space = false;
            }
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(line_out.trim_end());
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimal_normalises_nfc() {
        // "é" can be composed (1 codepoint) or decomposed (2). Minimal cleanup
        // forces NFC so a downstream tokeniser sees the canonical form.
        let decomposed = "e\u{0301}clipse";
        let cleaned = clean(decomposed, CleanupPreset::Minimal);
        assert_eq!(cleaned, "éclipse");
    }

    #[test]
    fn standard_strips_page_numbers_and_toc() {
        let input = "Page 12\nIntroduction.............3\nReal content\n";
        let cleaned = clean(input, CleanupPreset::Standard);
        assert!(cleaned.contains("Real content"));
        assert!(!cleaned.contains("Page 12"));
        assert!(!cleaned.contains("Introduction"));
    }

    #[test]
    fn standard_replaces_smart_quotes_and_dashes() {
        let cleaned = clean(
            "She said \u{201C}hello\u{201D} — and left.",
            CleanupPreset::Standard,
        );
        assert!(cleaned.contains('"'));
        assert!(cleaned.contains('-'));
        assert!(!cleaned.contains('\u{201C}'));
        assert!(!cleaned.contains('\u{2014}'));
    }

    #[test]
    fn aggressive_drops_pua() {
        let input = "Hello\u{F8FF}world";
        let cleaned = clean(input, CleanupPreset::Aggressive);
        assert_eq!(cleaned, "Helloworld");
    }

    #[test]
    fn collapse_blank_lines_keeps_one_blank() {
        let input = "a\n\n\n\nb";
        assert_eq!(collapse_blank_lines(input), "a\n\nb");
    }

    #[test]
    fn detects_em_dash_mojibake() {
        let text = format!("price \u{00E2}\u{20AC}\u{201C} 5 EUR");
        let issues = detect_mojibake(&text);
        assert_eq!(issues.len(), 1);
        assert!(issues[0].1.contains("em-dash"));
    }
}
