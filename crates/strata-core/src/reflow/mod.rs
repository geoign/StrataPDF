//! Reflow: turn fixed-layout pages into a linear document (headings, paragraphs,
//! lists, figures, tables, formulas) for Markdown/HTML display and export.
//!
//! The pipeline is heuristic and tuned for academic papers and Japanese books:
//! 1. extract rich text per page, gather document statistics (body font size,
//!    repeated header/footer lines, writing direction);
//! 2. per page: drop headers/footers, turn images and vector clusters into
//!    figures, order units by XY-cut, classify each unit;
//! 3. rebuild reference lists entry by entry ([`refs`]), cut other lists set with a
//!    hanging indent (glossaries, numbered items) into their entries ([`entries`]), and
//!    rebuild tables of contents and indexes as lists ([`toc`]);
//! 4. merge paragraphs split by column or page breaks.
//!
//! For horizontal text, the layout model of PyMuPDF Layout ([`crate::layout`])
//! labels each line (heading, caption, figure text, running head, footnote...);
//! its labels decide headings, running heads and figure labels, and split
//! blocks that mix them. The heuristics remain for what it does not cover and
//! for pages without its labels.

mod chars;
mod drops;
mod entries;
mod hyphen;
pub mod markup;
mod order;
pub mod output;
mod refs;
mod tate;
mod toc;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crossbeam_channel::{Receiver, unbounded};

use crate::doc::{Document, Engine, open_engine};
use crate::geom::RectF;
use crate::render::render_region_png;
use crate::rich::{RichBlock, RichLine, RichPage, reflow_flags};
use strata_ocr::layout::{CAPTION, FOOTNOTE, PAGE_FOOTER, PAGE_HEADER, PICTURE, SECTION_HEADER, TITLE};
use crate::text::FontInfo;

#[derive(Clone)]
pub struct ReflowOptions {
    pub strip_headers: bool,
    /// Pixels per point for figure/table crops.
    pub image_scale: f32,
    /// Pixels per point for formula crops (higher: they feed formula recognition).
    pub formula_scale: f32,
    /// Drop furigana (ruby) lines in Japanese text.
    pub drop_ruby: bool,
    /// Converts display formulas to LaTeX when set.
    pub formula: Option<std::sync::Arc<dyn strata_ocr::formula::FormulaEngine>>,
    /// Label lines with the layout model (horizontal text only).
    pub layout: bool,
}

impl Default for ReflowOptions {
    fn default() -> Self {
        ReflowOptions { strip_headers: true, image_scale: 2.0, formula_scale: 3.0, drop_ruby: true, formula: None, layout: true }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Style {
    pub bold: bool,
    pub italic: bool,
    pub sup: bool,
    pub sub: bool,
    pub mono: bool,
    /// LaTeX source of an inline formula (Markdown `$...$`).
    pub math: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Span {
    pub text: String,
    pub style: Style,
    /// External URI, or `#page-N` for links inside the document.
    pub link: Option<String>,
}

#[derive(Clone, Debug)]
pub enum Node {
    Heading { level: u8, spans: Vec<Span> },
    Paragraph { spans: Vec<Span> },
    ListItem { spans: Vec<Span> },
    Figure { image: usize, caption: Vec<Span> },
    /// Tables are kept as an image plus their raw text lines.
    Table { image: usize, caption: Vec<Span>, rows: Vec<String> },
    Formula { image: usize, text: String, latex: Option<String>, number: Option<String> },
    /// Footnote text, kept where it appears but skipped when joining paragraphs.
    Footnote { spans: Vec<Span> },
    /// Whole page as an image: no usable text layer (see [`needs_ocr`]).
    PageImage { image: usize, reason: String },
    /// Start of a page's content (0-based page index).
    PageStart { page: u32 },
    /// A block of a Markdown file as HTML (lists, code, tables, quotes), with its
    /// Markdown source. Images are `strata-img:<index into images>`.
    Html { html: String, md: String },
}

#[derive(Clone, Debug)]
pub struct ReflowImage {
    pub id: String,
    pub page: u32,
    pub bbox: RectF,
    pub width: u32,
    pub height: u32,
    pub png: Vec<u8>,
}

#[derive(Clone, Debug, Default)]
pub struct ReflowDoc {
    pub title: String,
    pub vertical: bool,
    pub nodes: Vec<Node>,
    pub images: Vec<ReflowImage>,
    /// Source position of each node: (0-based page, top y in page space).
    /// Used to keep the reading position when switching views.
    pub anchors: Vec<(u32, f32)>,
    /// Quality of the text layer another program's OCR left on scanned pages (`None`
    /// without such pages).
    pub ocr_layer: Option<crate::ocrq::LayerQuality>,
    /// Pages left out (0-based) and why: MuPDF could not load or run them, or ran past
    /// the time limit (`STRATA_PAGE_TIME_LIMIT`).
    pub skipped: Vec<(u32, String)>,
}

impl ReflowDoc {
    fn fill_anchors(&mut self, a: (u32, f32)) {
        while self.anchors.len() < self.nodes.len() {
            self.anchors.push(a);
        }
    }
}

/// Region label from a layout-analysis model (not used by the heuristics yet).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegionKind {
    Text,
    Title,
    Figure,
    Table,
    Formula,
    Caption,
    Header,
    Footer,
    List,
}

#[derive(Clone, Debug)]
pub struct RegionHint {
    pub page: u32,
    pub bbox: RectF,
    pub kind: RegionKind,
    pub latex: Option<String>,
}

#[derive(Clone, Debug)]
pub enum ReflowEvent {
    Progress { done: usize, total: usize },
    Done(Arc<ReflowDoc>),
    Error(String),
}

impl Document {
    /// Build the reflowed document on a background thread with its own instance.
    pub fn reflow(&self, opts: ReflowOptions, cancel: Arc<AtomicBool>) -> Receiver<ReflowEvent> {
        let (tx, rx) = unbounded();
        let path = self.info().path.clone();
        let password = self.password();
        let waker = self.waker();
        let ocr = self.ocr_store().clone();
        let serial = crate::doc::needs_serial_rendering(&path);
        if let Some(kind) = markup::kind_of(&path) {
            let pages = self.info().page_count;
            std::thread::Builder::new()
                .name("strata-reflow".into())
                .spawn(move || {
                    let ev = match markup::read(&path) {
                        Ok(text) => ReflowEvent::Done(Arc::new(markup::build(&path, &text, kind, pages))),
                        Err(e) => ReflowEvent::Error(e.to_string()),
                    };
                    let _ = tx.send(ev);
                    waker();
                })
                .ok();
            return rx;
        }
        std::thread::Builder::new()
            .name("strata-reflow".into())
            .spawn(move || {
                let ev = match open_engine(&path, password.as_deref()) {
                    Ok((eng, _)) => {
                        let progress = |done, total| {
                            let _ = tx.send(ReflowEvent::Progress { done, total });
                            waker();
                        };
                        drops::start();
                        match build(&eng, &opts, &progress, &cancel, &ocr, serial) {
                            Ok(Some(doc)) => {
                                drops::finish(&path.to_string_lossy());
                                ReflowEvent::Done(Arc::new(doc))
                            }
                            Ok(None) => return,
                            Err(e) => ReflowEvent::Error(e),
                        }
                    }
                    Err(e) => ReflowEvent::Error(e.to_string()),
                };
                let _ = tx.send(ev);
                waker();
            })
            .ok();
        rx
    }
}

// ------------------------------------------------------------------ analysis

struct PageData {
    page: u32,
    rich: RichPage,
    links: Vec<(RectF, String)>,
    dl: Option<mupdf::DisplayList>,
    /// The text came from OCR.
    ocr: bool,
    /// The text is OCR output (ours, or a text layer over a page scan): type
    /// sizes are estimates.
    scan: bool,
    /// Lines found by the layout model: box, class and region (empty without it).
    layout: Vec<(RectF, usize, usize)>,
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32, 0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0xFF00..=0xFFEF | 0x3000..=0x303F)
}

fn is_math_font(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    // STIX is a text family too (STIX-Regular, STIXTwoText set whole papers);
    // its math fonts are "STIXMath", "STIXTwoMath", "STIXSize…", "STIXIntegrals…"
    // and "STIXGeneral" (symbols), matched by "math" or listed here.
    const KEYS: [&str; 21] = [
        "math", "cmmi", "cmsy", "cmex", "msbm", "msam", "symbol", "stixgeneral", "stixsize", "stixintegrals", "stixvariants", "stixnonunicode", "mt extra", "mtextra", "euclid", "mathematicalpi", "txsy", "txmi", "rtxmi", "mtsy", "mtmi",
    ];
    KEYS.iter().any(|k| n.contains(k)) || n.contains("cambria math")
}

/// Bold or italic from the font, including naming conventions MuPDF does not
/// recognise: "AdvOTc022ae45.B" (Adobe-subset suffixes .B, .I, .BI),
/// "Minion-Semibold", "Helvetica-BoldOblique".
fn font_bold(f: &FontInfo) -> bool {
    let n = f.name.to_ascii_lowercase();
    f.bold || n.contains("bold") || n.contains("semibold") || n.contains("heavy") || n.contains("black") || n.ends_with(".b") || n.ends_with(".bi") || n.ends_with("-bd") || n.ends_with(",bd")
}

fn font_italic(f: &FontInfo) -> bool {
    let n = f.name.to_ascii_lowercase();
    f.italic || n.contains("italic") || n.contains("oblique") || n.ends_with(".i") || n.ends_with(".bi") || n.ends_with("-it")
}

fn is_math_char(c: char) -> bool {
    matches!(c as u32, 0x2200..=0x22FF | 0x2A00..=0x2AFF | 0x1D400..=0x1D7FF | 0x2190..=0x21FF | 0x27C0..=0x27EF | 0x0391..=0x03C9)
        || "=+±×÷≤≥≈∝∞∑∏∫√∂∇".contains(c)
}

/// Some producers (Chromium, Word) write vertical text glyph by glyph, which
/// MuPDF reports as a stack of one-character horizontal lines. Rebuild such
/// blocks into a single vertical line (a column) read top to bottom.
fn normalize_vertical(p: &mut RichPage) {
    for b in &mut p.blocks {
        let RichBlock::Text { bbox, lines } = b else { continue };
        if lines.len() < 2 {
            continue;
        }
        let glyphs = |l: &RichLine| l.chars.iter().filter(|c| !c.c.is_whitespace()).count();
        let chars: usize = lines.iter().map(glyphs).sum();
        let single = lines.iter().filter(|l| glyphs(l) <= 1).count();
        let size = lines.iter().map(line_size).fold(0.0f32, f32::max).max(1.0);
        // Characters stacked one per line: written vertically (an OCR text layer of
        // vertical text puts every character on a line of its own), or a tall narrow
        // block of horizontal one-character lines.
        let stacked = lines.iter().all(|l| l.vertical) || (bbox.height() > bbox.width() * 2.0 && bbox.width() < size * 1.8);
        if !(stacked && single * 10 >= lines.len() * 8 && chars >= 2) {
            continue;
        }
        // The columns, right to left: characters whose centres line up. (Ruby, set
        // beside its column, makes a thin column of its own.)
        let mut all: Vec<crate::rich::RichChar> = lines.drain(..).flat_map(|l| l.chars).filter(|c| !c.c.is_whitespace()).collect();
        all.sort_by(|a, b| b.bbox.center().0.total_cmp(&a.bbox.center().0));
        let mut cols: Vec<(f32, Vec<crate::rich::RichChar>)> = Vec::new();
        for c in all {
            let x = c.bbox.center().0;
            match cols.last_mut() {
                Some((cx, col)) if (x - *cx).abs() <= c.size.max(1.0) * 0.5 => {
                    col.push(c);
                    *cx += (x - *cx) / col.len() as f32;
                }
                _ => cols.push((x, vec![c])),
            }
        }
        for (_, mut col) in cols {
            col.sort_by(|a, b| a.bbox.y0.total_cmp(&b.bbox.y0));
            // A wide gap down the column parts two lines (a heading above its text).
            let mut start = 0;
            for k in 1..=col.len() {
                if k == col.len() || col[k].bbox.y0 - col[k - 1].bbox.y1 > col[k].size.max(col[k - 1].size) * 2.0 {
                    let part: Vec<_> = col[start..k].to_vec();
                    let lb = part.iter().skip(1).fold(part[0].bbox, |r, c| r.union(&c.bbox));
                    lines.push(RichLine { bbox: lb, vertical: true, dir: [0.0, 1.0], joined: false, chars: part });
                    start = k;
                }
            }
        }
    }
}

/// The combining mark for a spacing accent.
fn combining(c: char) -> Option<char> {
    match c {
        '\u{00B4}' => Some('\u{0301}'),
        '\u{0060}' => Some('\u{0300}'),
        '\u{00A8}' => Some('\u{0308}'),
        '\u{02C6}' => Some('\u{0302}'),
        '\u{02DC}' => Some('\u{0303}'),
        '\u{02C7}' => Some('\u{030C}'),
        '\u{00B8}' => Some('\u{0327}'),
        '\u{02DA}' => Some('\u{030A}'),
        '\u{00AF}' => Some('\u{0304}'),
        '\u{02D8}' => Some('\u{0306}'),
        '\u{02D9}' => Some('\u{0307}'),
        '\u{02DB}' => Some('\u{0328}'),
        '\u{02DD}' => Some('\u{030B}'),
        _ => None,
    }
}

/// Accents drawn as glyphs of their own (a spacing "¨", or a combining mark
/// in the wrong place) moved onto the letter they are drawn over: the
/// neighbouring letter, before or after, that they overlap most. PDFs put
/// them before the letter ("Universit´e") or after it ("Hu¨bscher" draws the
/// "¨" back over the "u").
fn attach_accents(chars: &[crate::rich::RichChar]) -> Vec<crate::rich::RichChar> {
    let accent = |c: char| combining(c).is_some() || ('\u{0300}'..='\u{036F}').contains(&c);
    if !chars.iter().any(|c| accent(c.c)) {
        return chars.to_vec();
    }
    let letter = |k: usize| chars.get(k).is_some_and(|c| c.c.is_alphabetic() && !accent(c.c));
    // Base letter of each accent.
    let mut base: Vec<Option<usize>> = vec![None; chars.len()];
    for (i, c) in chars.iter().enumerate() {
        if !accent(c.c) {
            continue;
        }
        let overlap = |k: usize| {
            let b = &chars[k].bbox;
            b.x1.min(c.bbox.x1) - b.x0.max(c.bbox.x0)
        };
        // The letters before and after it, across a space ("Universita` degli").
        let before = (1..=2).filter_map(|d| i.checked_sub(d)).find(|&k| !chars[k].c.is_whitespace());
        let after = (i + 1..=i + 2).find(|&k| chars.get(k).is_some_and(|c| !c.c.is_whitespace()));
        let cands: Vec<usize> = [before, after].into_iter().flatten().filter(|&k| letter(k)).collect();
        // On a tie (a spacing accent between two letters), the letter before it.
        let best = cands.into_iter().rev().max_by(|&a, &b| overlap(a).total_cmp(&overlap(b)));
        // "`" is also the backquote of code and quotes ("`inline`"), set beside the
        // letters; as a grave accent it is drawn over its letter.
        base[i] = best.filter(|&k| c.c != '`' || overlap(k) > (c.bbox.x1 - c.bbox.x0) * 0.25);
    }
    let mut out = Vec::with_capacity(chars.len());
    for (k, c) in chars.iter().enumerate() {
        if base[k].is_some() {
            continue;
        }
        let marked = base.contains(&Some(k));
        // A dotless i carries the accent of "í" ("Reykjavı́k").
        out.push(if marked && c.c == 'ı' { crate::rich::RichChar { c: 'i', ..*c } } else { *c });
        for (i, b) in base.iter().enumerate() {
            if *b == Some(k) {
                let m = combining(chars[i].c).unwrap_or(chars[i].c);
                out.push(crate::rich::RichChar { c: m, ..*c });
            }
        }
    }
    out
}

/// Precompose spacing accents that PDFs place before the base letter
/// ("Universit´e" -> "Université"). Not "`": a grave accent has been attached
/// by its position already ([`attach_accents`]); one left over is a backquote.
fn fix_accents(s: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    if !s.chars().any(|c| combining(c).is_some()) {
        return s.to_string();
    }
    let v: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < v.len() {
        match (combining(v[i]), v.get(i + 1)) {
            (Some(m), Some(&n)) if n.is_alphabetic() && v[i] != '`' => {
                out.push(n);
                out.push(m);
                i += 2;
            }
            _ => {
                out.push(v[i]);
                i += 1;
            }
        }
    }
    out.nfc().collect()
}

/// Why a page's text layer is unusable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OcrNeed {
    /// No text on an image-covered page.
    Scan,
    /// No text, the letters being drawn as outlines ([`RichPage::outlined`]).
    Outlined,
    /// Mostly undecodable characters (fonts without ToUnicode).
    BrokenFont,
}

impl OcrNeed {
    /// The reason, as shown to the user.
    pub fn reason(self) -> &'static str {
        match self {
            OcrNeed::Scan => "テキスト層のないスキャンページ",
            OcrNeed::Outlined => "文字がアウトライン（図形）で描かれ、テキスト層のないページ",
            OcrNeed::BrokenFont => "文字コードを復元できないフォント（ToUnicode なし）",
        }
    }
}

/// Why a page's text layer is unusable, if it is ([`ocr_need`]), as shown to the user.
pub fn needs_ocr(p: &RichPage) -> Option<String> {
    ocr_need(p).map(|n| n.reason().to_string())
}

/// Whether a page's text layer is unusable, and why. Characters too small to see do not
/// count: reflow drops them, so the choice of pages to OCR has to judge without them too.
pub fn ocr_need(p: &RichPage) -> Option<OcrNeed> {
    let (total, bad, image_area) = text_and_images(p);
    let page_area = (p.width * p.height).max(1.0);
    if total < 20 && image_area > page_area * 0.5 {
        Some(OcrNeed::Scan)
    } else if total < 20 && p.outlined {
        Some(OcrNeed::Outlined)
    } else if total >= 20 && bad as f32 > total as f32 * 0.3 {
        Some(OcrNeed::BrokenFont)
    } else {
        None
    }
}

/// Visible characters of a page's body (not its top and bottom 5%), how many of them
/// are undecodable, and the area its images cover.
pub(crate) fn text_and_images(p: &RichPage) -> (usize, usize, f32) {
    let (mut total, mut bad) = (0usize, 0usize);
    let mut image_area = 0.0f32;
    for b in &p.blocks {
        match b {
            RichBlock::Text { lines, .. } => {
                // (Not the stamp a library or a journal site put in the margin of every
                // scanned page, "NII-Electronic Library Service".)
                for l in lines.iter().filter(|l| l.bbox.y0 > p.height * 0.05 && l.bbox.y1 < p.height * 0.95) {
                    for c in &l.chars {
                        if c.c.is_whitespace() || c.size < MIN_VISIBLE_SIZE {
                            continue;
                        }
                        total += 1;
                        let u = c.c as u32;
                        if c.c == '\u{FFFD}' || u < 0x20 || (0xE000..=0xF8FF).contains(&u) || (0x80..0xA0).contains(&u) {
                            bad += 1;
                        }
                    }
                }
            }
            RichBlock::Image { bbox } => image_area += bbox.width() * bbox.height(),
            _ => {}
        }
    }
    (total, bad, image_area)
}

/// A publisher's cover sheet ("To cite this article", "Downloaded from", terms of
/// use), put before or after the article by a journal site or a library: no content.
fn cover_sheet(p: &RichPage) -> bool {
    const MARKS: [&str; 37] = [
        "to cite this article",
        "link to published version",
        "link to publication record",
        "general rights",
        "take down policy",
        "take-down policy",
        "citation for published version",
        "please refer to any applicable terms of use",
        "publisher's pdf, also known as",
        "cite this article as",
        "article in press",
        "unedited version of this manuscript",
        "before final publication",
        "accepted manuscript",
        "to link to this article",
        "submit your article",
        "view related articles",
        "view crossmark data",
        "article views:",
        "full terms & conditions",
        "full terms and conditions",
        "terms and conditions of access and use",
        "downloaded from",
        "downloaded by",
        "this content downloaded",
        "use of this article is subject to",
        "view the article online",
        "your use of the jstor archive",
        "jstor is a not-for-profit",
        "stable url",
        "please scroll down for article",
        "citation details",
        "how to cite",
        "rights and permissions",
        "copyright and permissions",
        "the following article is",
        "this article may be used for",
    ];
    let mut text = String::new();
    for b in &p.blocks {
        if let RichBlock::Text { lines, .. } = b {
            for l in lines {
                text.push_str(&l.text().to_lowercase());
                text.push(' ');
            }
        }
    }
    if text.chars().count() > 6000 {
        return false;
    }
    // Banners that run on every page of a manuscript ("Article in Press",
    // "Accepted manuscript", "Downloaded from") count less than the cover's own lines.
    const WEAK: [&str; 8] = ["article in press", "accepted manuscript", "downloaded from", "downloaded by", "rights and permissions", "how to cite", "citation details", "stable url"];
    let (mut strong, mut weak) = (0, 0);
    for m in MARKS.iter().filter(|m| text.contains(*m)) {
        if WEAK.contains(m) {
            weak += 1;
        } else {
            strong += 1;
        }
    }
    strong >= 2 || (strong >= 1 && weak >= 2)
}

/// A link whose URI lost its scheme ("www.nature.com/reprints" resolved against the
/// file) is a web address again.
fn web_uri(uri: String) -> String {
    let rest = uri.strip_prefix("file://").or_else(|| uri.strip_prefix("file:")).unwrap_or("");
    let rest = rest.trim_start_matches('/');
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let web = host.starts_with("www.") || (host.contains('.') && !host.contains(':') && host.rsplit('.').next().is_some_and(|t| t.len() >= 2 && t.chars().all(|c| c.is_ascii_alphabetic())));
    if !rest.is_empty() && web { format!("https://{rest}") } else { uri }
}

/// A scanned page with a text layer over the image (another program's OCR).
pub(crate) fn scanned_with_text(p: &RichPage) -> bool {
    let area = p.width * p.height;
    p.blocks.iter().any(|b| matches!(b, RichBlock::Image { bbox } if bbox.width() * bbox.height() > area * 0.7))
        && p.blocks.iter().map(|b| if let RichBlock::Text { lines, .. } = b { lines.iter().map(|l| l.chars.len()).sum() } else { 0 }).sum::<usize>() > 100
}

/// Bytes of a PDF page's content streams and form XObjects as stored: how much the
/// page draws, known before running it (0 for other formats).
fn content_bytes(eng: &Engine, page: i32) -> usize {
    let Engine::Pdf(pdf) = eng else { return 0 };
    let Ok(obj) = pdf.find_page(page) else { return 0 };
    let length = |o: &mupdf::pdf::PdfObject| o.get_dict("Length").ok().flatten().and_then(|l| l.as_int().ok()).unwrap_or(0).max(0) as usize;
    let mut n = 0;
    if let Ok(Some(c)) = obj.get_dict("Contents") {
        if c.is_array().unwrap_or(false) {
            n += (0..c.len().unwrap_or(0) as i32).filter_map(|i| c.get_array(i).ok().flatten()).map(|s| length(&s)).sum::<usize>();
        } else {
            n += length(&c);
        }
    }
    if let Ok(Some(xobjects)) = obj.get_dict_inheritable("Resources").map(|r| r.and_then(|r| r.get_dict("XObject").ok().flatten())) {
        for i in 0..xobjects.dict_len().unwrap_or(0) as i32 {
            if let Ok(Some(x)) = xobjects.get_dict_val(i)
                && x.get_dict("Subtype").ok().flatten().and_then(|t| t.as_name().ok()).is_some_and(|t| t == b"Form")
            {
                n += length(&x);
            }
        }
    }
    n
}

/// Size in points below which a character is not seen on the page: a text layer set
/// smaller is not where the print is. (A caption that a scanned page's text layer set
/// at size zero, all on one point, came out a letter per line; the OCR layer of
/// 地質ニュース 1987 has every page's text at 0.4 pt in a corner of the page.)
pub(crate) const MIN_VISIBLE_SIZE: f32 = 1.0;

/// Drop characters too small to see ([`MIN_VISIBLE_SIZE`]).
fn drop_invisible_chars(p: &mut RichPage) {
    for b in &mut p.blocks {
        if let RichBlock::Text { lines, .. } = b {
            for l in lines.iter_mut() {
                // (Control characters too: a BEL after every heading number of one
                // publisher hid the numbering from the heading rules.)
                l.chars.retain(|c| c.size >= MIN_VISIBLE_SIZE && (!c.c.is_control() || c.c == '\t'));
            }
            lines.retain(|l| !l.chars.is_empty());
        }
    }
    p.blocks.retain(|b| !matches!(b, RichBlock::Text { lines, .. } if lines.is_empty()));
}

/// Drop the spaces that OCR text layers put at the start and end of lines: they
/// would read as a paragraph indent, and keep a space where a line-end hyphen is
/// joined ("char acteristics").
fn trim_line_spaces(p: &mut RichPage) {
    for b in &mut p.blocks {
        if let RichBlock::Text { lines, .. } = b {
            for l in lines.iter_mut() {
                while l.chars.last().is_some_and(|c| c.c.is_whitespace()) {
                    l.chars.pop();
                }
                // (An ideographic space opens a Japanese paragraph: it stays.)
                let lead = l.chars.iter().take_while(|c| c.c.is_whitespace() && c.c != '\u{3000}').count();
                l.chars.drain(..lead);
            }
            lines.retain(|l| !l.chars.is_empty());
        }
    }
}

/// A page's text, a line per line.
pub(crate) fn page_text(p: &RichPage) -> String {
    let mut s = String::new();
    for b in &p.blocks {
        if let RichBlock::Text { lines, .. } = b {
            for l in lines {
                s.extend(l.chars.iter().map(|c| c.c));
                s.push('\n');
            }
        }
    }
    s
}

/// Share of the characters of a page's text layer that sit on plausible lines:
/// running text (function words, or mostly words of three letters and more)
/// or Japanese with kana and punctuation. OCR of figures and bad recognitions
/// give runs of symbols, stray letters and unrelated kanji.
pub(crate) fn ocr_layer_quality(p: &RichPage) -> f32 {
    let (mut good, mut total) = (0usize, 0usize);
    for b in &p.blocks {
        let RichBlock::Text { lines, .. } = b else { continue };
        for l in lines {
            let t = l.text();
            let n = t.chars().filter(|c| !c.is_whitespace()).count();
            // Too short to judge (OCR layers can hold a word or a character per line).
            if n < 4 {
                continue;
            }
            total += n;
            let cjk = t.chars().filter(|&c| is_cjk(c)).count();
            let plausible = if cjk * 2 >= n {
                let kana = t.chars().filter(|c| ('\u{3041}'..='\u{3096}').contains(c)).count();
                // (Recognised text runs on; figure garbage is scattered with spaces.)
                let spaces = t.chars().filter(|c| *c == ' ').count();
                (kana * 6 >= cjk || (cjk >= 10 && t.contains(['。', '、', '，', '．']))) && spaces * 4 < cjk
            } else {
                let words: Vec<&str> = t.split_whitespace().collect();
                let wordy = words.iter().filter(|w| {
                    let letters = w.chars().filter(|c| c.is_alphabetic()).count();
                    letters >= 3 && letters * 10 >= w.chars().count() * 7
                });
                prose_like(&t) || (!words.is_empty() && wordy.count() * 2 >= words.len())
            };
            if plausible {
                good += n;
            }
        }
    }
    if total < 200 { 1.0 } else { good as f32 / total as f32 }
}

fn digits_key(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).map(|c| if c.is_ascii_digit() { '#' } else { c }).collect()
}

fn line_size(l: &RichLine) -> f32 {
    let mut v: Vec<f32> = l.chars.iter().map(|c| c.size).collect();
    v.sort_by(f32::total_cmp);
    v[v.len() / 2]
}

/// Typical body font size: the size carrying the most characters.
fn body_size<'a>(pages: impl IntoIterator<Item = &'a PageData>) -> f32 {
    let mut hist: HashMap<i32, usize> = HashMap::new();
    for p in pages {
        for b in &p.rich.blocks {
            if let RichBlock::Text { lines, .. } = b {
                for l in lines {
                    for c in &l.chars {
                        *hist.entry((c.size * 2.0).round() as i32).or_default() += 1;
                    }
                }
            }
        }
    }
    hist.into_iter().max_by_key(|e| e.1).map(|e| e.0 as f32 / 2.0).unwrap_or(10.0)
}

/// Header/footer line keys that repeat across pages.
fn repeated_margin_lines(pages: &[PageData]) -> HashMap<String, usize> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    // The margin lines of scanned pages, for the similar ones below.
    let mut scanned: Vec<Vec<(String, std::collections::HashSet<(char, char)>)>> = Vec::new();
    for p in pages {
        let h = p.rich.height;
        let mut seen = std::collections::HashSet::new();
        for b in &p.rich.blocks {
            if let RichBlock::Text { lines, .. } = b {
                for l in lines {
                    if l.bbox.y1 < h * 0.15 || l.bbox.y0 > h * 0.85 {
                        let k = digits_key(&l.text());
                        if !k.is_empty() && seen.insert(k.clone()) {
                            *counts.entry(k).or_default() += 1;
                        }
                    }
                }
            }
        }
        if p.scan {
            scanned.push(seen.into_iter().filter(|k| k.chars().count() >= 6).map(|k| (k.clone(), bigrams(&k))).collect());
        }
    }
    // OCR spells a running head a little differently from page to page ("5-ll地球の
    // 誕生と…" beside "#-##地球の誕生と…"): a key also counts the scanned pages with a
    // line sharing most of its character pairs.
    if scanned.len() >= 4 && scanned.iter().map(Vec::len).sum::<usize>() <= 4000 {
        // (Of about the same length too: a line where the extractor ran body text into the
        // running head shares the head's pairs but is no running head.)
        let similar = |a: &std::collections::HashSet<(char, char)>, b: &std::collections::HashSet<(char, char)>| {
            let (short, long) = (a.len().min(b.len()), a.len().max(b.len()));
            short * 100 >= long * 85 && a.intersection(b).count() * 10 >= long * 8
        };
        for page in &scanned {
            for (k, g) in page {
                let n = scanned.iter().filter(|other| other.iter().any(|(o, og)| o == k || similar(g, og))).count();
                let c = counts.entry(k.clone()).or_default();
                *c = (*c).max(n);
            }
        }
    }
    counts
}

/// Text without spaces, punctuation and marks, for comparing OCR readings.
fn compact_text(t: &str) -> String {
    t.chars().filter(|c| c.is_alphanumeric() && !c.is_ascii_digit()).flat_map(char::to_lowercase).collect()
}

/// A running head giving the article's title or authors (`marks`: compacted title
/// and author lines of the first page, with whether each is authors), as OCR reads
/// it: "長岡正利", "曽屋龍典ほか", the title with a character or two wrong. (Not a
/// heading that a word of the title makes up.)
fn running_head_of(t: &str, marks: &[(String, bool)]) -> bool {
    let c = compact_text(t);
    let c = c.strip_suffix("ほか").or_else(|| c.strip_suffix("他")).or_else(|| c.strip_suffix("etal")).unwrap_or(&c).to_string();
    if c.chars().count() < 3 {
        return false;
    }
    let g = bigrams(&c);
    marks.iter().any(|(m, authors)| {
        if *authors && m.contains(&c) {
            return true;
        }
        let mg = bigrams(m);
        let (short, long) = (g.len().min(mg.len()), g.len().max(mg.len()));
        short * 100 >= long * 70 && g.intersection(&mg).count() * 10 >= long * 7
    })
}

fn bigrams(s: &str) -> std::collections::HashSet<(char, char)> {
    let c: Vec<char> = s.chars().filter(|c| !c.is_whitespace()).collect();
    c.windows(2).map(|w| (w[0], w[1])).collect()
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum UnitKind {
    Text,
    Figure,
}

#[derive(Clone)]
struct Unit {
    kind: UnitKind,
    bbox: RectF,
    lines: Vec<RichLine>,
    /// Layout class of most of its text.
    class: Option<usize>,
    /// Layout region of most of its text.
    group: Option<usize>,
    /// Its part in a reference list (see [`refs`]).
    refs: refs::Ref,
}

impl Unit {
    fn text(&self) -> String {
        let mut s = String::new();
        for (i, l) in self.lines.iter().enumerate() {
            if i > 0 {
                s.push(' ');
            }
            s.push_str(&l.text());
        }
        s
    }
    fn size(&self) -> f32 {
        let mut v: Vec<f32> = self.lines.iter().flat_map(|l| l.chars.iter().map(|c| c.size)).collect();
        if v.is_empty() {
            return 0.0;
        }
        v.sort_by(f32::total_cmp);
        v[v.len() / 2]
    }
    fn frac(&self, f: impl Fn(&crate::rich::RichChar) -> bool) -> f32 {
        let (mut n, mut k) = (0usize, 0usize);
        for l in &self.lines {
            for c in &l.chars {
                if !c.c.is_whitespace() {
                    n += 1;
                    if f(c) {
                        k += 1;
                    }
                }
            }
        }
        if n == 0 { 0.0 } else { k as f32 / n as f32 }
    }
    fn chars(&self) -> usize {
        self.lines.iter().map(|l| l.chars.len()).sum()
    }
}

fn union(a: RectF, b: RectF) -> RectF {
    a.union(&b)
}

fn overlap_frac(inner: &RectF, outer: &RectF) -> f32 {
    let x0 = inner.x0.max(outer.x0);
    let y0 = inner.y0.max(outer.y0);
    let x1 = inner.x1.min(outer.x1);
    let y1 = inner.y1.min(outer.y1);
    if x1 <= x0 || y1 <= y0 {
        return 0.0;
    }
    let a = (inner.width() * inner.height()).max(1e-3);
    (x1 - x0) * (y1 - y0) / a
}

/// The box of a line without its blanks (OCR lines end in spaces that reach into the gutter).
fn ink_box(l: &RichLine) -> RectF {
    let b = l.chars.iter().filter(|c| !c.c.is_whitespace()).fold(RectF::EMPTY, |a, c| a.union(&c.bbox));
    if b.is_empty() { l.bbox } else { b }
}

/// Layout class and region of a line: those of the layout line holding most of its characters.
fn line_class(layout: &[(RectF, usize, usize)], l: &RichLine) -> Option<(usize, usize)> {
    let cand: Vec<&(RectF, usize, usize)> = layout.iter().filter(|(r, ..)| overlap_frac(&l.bbox, r) > 0.0).collect();
    match cand.len() {
        0 => None,
        1 => Some((cand[0].1, cand[0].2)),
        _ => {
            let mut votes: HashMap<(usize, usize), usize> = HashMap::new();
            for c in &l.chars {
                let (x, y) = ((c.bbox.x0 + c.bbox.x1) / 2.0, (c.bbox.y0 + c.bbox.y1) / 2.0);
                if let Some((_, k, g)) = cand.iter().find(|(r, ..)| r.x0 <= x && x <= r.x1 && r.y0 <= y && y <= r.y1) {
                    *votes.entry((*k, *g)).or_default() += 1;
                }
            }
            votes.into_iter().max_by_key(|&(k, n)| (n, std::cmp::Reverse(k))).map(|(k, _)| k)
        }
    }
}

/// The class and region of most characters of the lines.
fn majority_class(lines: &[(RichLine, Option<(usize, usize)>)]) -> Option<(usize, usize)> {
    let mut votes: HashMap<(usize, usize), usize> = HashMap::new();
    for (l, c) in lines {
        if let Some(c) = c {
            *votes.entry(*c).or_default() += l.chars.len();
        }
    }
    votes.into_iter().max_by_key(|&(k, n)| (n, std::cmp::Reverse(k))).map(|(k, _)| k)
}

/// Blocks of one layout region (the extractor splits some paragraphs, captions
/// and reference entries into a block per line) become one unit, if they share
/// a column. A reference list taken for one region is split into its entries
/// again by [`refs::Refs::page`].
fn merge_regions(units: Vec<Unit>, ocr: bool) -> Vec<Unit> {
    let mut out: Vec<Unit> = Vec::with_capacity(units.len());
    for u in units {
        // Type of a clearly different size (a section label over a title) stays apart.
        let size = u.size();
        if let Some(g) = u.group
            && let Some(o) = out.iter_mut().find(|o| {
                let os = o.size();
                o.group == Some(g)
                    && o.kind == UnitKind::Text
                    && o.bbox.x0 < u.bbox.x1
                    && u.bbox.x0 < o.bbox.x1
                    && (os - size).abs() <= os.max(size) * 0.15
                    // Within one column: joining must not widen the wider block by more
                    // than a few ems (ragged line ends do; a region spanning two columns
                    // would otherwise interleave them).
                    && o.bbox.union(&u.bbox).width() <= o.bbox.width().max(u.bbox.width()) + size.max(os) * 4.0
                    // Nor far apart down the page (an OCR engine's block can hold a
                    // masthead and the abstract far below it).
                    && (!ocr || (u.bbox.y0 - o.bbox.y1).max(o.bbox.y0 - u.bbox.y1) <= size.max(os) * 3.0)
            })
        {
            o.bbox = o.bbox.union(&u.bbox);
            o.lines.extend(u.lines);
            sort_rows(&mut o.lines);
            continue;
        }
        out.push(u);
    }
    out
}

/// Lines in reading order: rows by their vertical overlap (a superscript or
/// a change of font splits a visual line into several extracted lines, whose
/// tops differ: sorting by the top put "3, Kentaro" before "Keishiro"), top to
/// bottom, each row left to right.
fn sort_rows(lines: &mut [RichLine]) {
    let order = row_order(lines);
    let sorted: Vec<RichLine> = order.into_iter().map(|i| lines[i].clone()).collect();
    lines.clone_from_slice(&sorted);
}

/// The indices of the lines in reading order (see [`sort_rows`]).
fn row_order(lines: &[RichLine]) -> Vec<usize> {
    let mut by_y: Vec<usize> = (0..lines.len()).collect();
    by_y.sort_by(|&a, &b| (lines[a].bbox.y0 + lines[a].bbox.y1).total_cmp(&(lines[b].bbox.y0 + lines[b].bbox.y1)));
    let mut rows: Vec<(f32, f32)> = Vec::new();
    let mut keyed: Vec<(usize, f32, usize)> = Vec::with_capacity(lines.len());
    for &i in &by_y {
        let b = lines[i].bbox;
        match rows.last_mut() {
            Some((y0, y1)) if b.y1.min(*y1) - b.y0.max(*y0) >= 0.5 * b.height().min(*y1 - *y0) => {
                *y0 = y0.min(b.y0);
                *y1 = y1.max(b.y1);
            }
            _ => rows.push((b.y0, b.y1)),
        }
        keyed.push((rows.len() - 1, b.x0, i));
    }
    keyed.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)));
    keyed.into_iter().map(|k| k.2).collect()
}

/// A drop cap (a large initial letter set beside the first lines of a
/// paragraph, "T" + "he carbon content…") goes back to the start of the
/// paragraph's first line.
fn attach_drop_caps(units: Vec<Unit>, body: f32) -> Vec<Unit> {
    let mut slots: Vec<Option<Unit>> = units.into_iter().map(Some).collect();
    for i in 0..slots.len() {
        let Some(cap) = slots[i].as_ref() else { continue };
        let t = cap.text();
        let t = t.trim();
        if cap.kind != UnitKind::Text || t.chars().count() != 1 || !t.chars().all(char::is_uppercase) || cap.size() < body * 1.6 {
            continue;
        }
        let cb = cap.bbox;
        // The paragraph whose first line starts just right of the cap, at its top.
        let target = (0..slots.len()).find(|&k| {
            k != i && slots[k].as_ref().is_some_and(|u| {
                u.kind == UnitKind::Text
                    && u.lines.first().is_some_and(|l| {
                        l.bbox.x0 >= cb.x1 - 1.0 && l.bbox.x0 - cb.x1 < body * 2.0 && (l.bbox.y0 - cb.y0).abs() < cb.height() * 0.6 && l.text().trim_start().starts_with(char::is_lowercase)
                    })
            })
        });
        if let Some(k) = target {
            let cap = slots[i].take().unwrap();
            let u = slots[k].as_mut().unwrap();
            let line = &mut u.lines[0];
            let mut first: Vec<crate::rich::RichChar> = cap.lines.into_iter().flat_map(|l| l.chars).filter(|c| !c.c.is_whitespace()).collect();
            // At the paragraph's type size (the cap's size would read as a heading).
            let size = line.chars.first().map_or(body, |c| c.size);
            // (On the line's baseline too.)
            let base = line.chars.first().map_or(line.bbox.y1, |c| c.origin[1]);
            for c in &mut first {
                c.size = size;
                c.bbox = RectF { x0: line.bbox.x0 - size * 0.6, x1: line.bbox.x0, y0: line.bbox.y0, y1: line.bbox.y1 };
                c.origin = [c.bbox.x0, base];
            }
            first.append(&mut line.chars);
            line.chars = first;
            line.bbox.x0 -= size * 0.6;
            u.bbox = u.bbox.union(&cb);
        }
    }
    slots.into_iter().flatten().collect()
}

/// Paragraphs run together in one unit (the extractor and the layout model
/// can put several in one block): a new one starts where a line stops well
/// short of the right edge and the next line is indented from the unit's
/// usual left edge. A hanging indent (reference lists: the first line out to
/// the left) is not such an indent.
/// Paragraphs of vertical text that one unit runs together: a paragraph opens
/// with a column set a character or so below the top of the others, after a
/// column that ends a sentence.
fn split_vertical_paragraphs(units: Vec<Unit>, body: f32) -> Vec<Unit> {
    let mut out: Vec<Unit> = Vec::with_capacity(units.len());
    for mut u in units {
        if u.kind != UnitKind::Text || u.lines.len() < 2 || !u.lines.iter().all(|l| l.vertical) {
            out.push(u);
            continue;
        }
        // Columns right to left.
        u.lines.sort_by(|a, b| b.bbox.x1.total_cmp(&a.bbox.x1));
        // The usual top: the most common start of the columns.
        let starts: Vec<f32> = u.lines.iter().map(|l| l.bbox.y0).collect();
        let top = starts.iter().copied().max_by_key(|&y| starts.iter().filter(|&&s| (s - y).abs() < body * 0.3).count()).unwrap_or(u.bbox.y0);
        let cuts: Vec<usize> = (1..u.lines.len())
            .filter(|&k| {
                let indent = u.lines[k].bbox.y0 - top;
                ends_sentence(&u.lines[k - 1].text()) && indent > body * 0.6 && indent < body * 4.0
            })
            .collect();
        if cuts.is_empty() {
            out.push(u);
            continue;
        }
        let Unit { lines, class, group, .. } = u;
        let mut parts: Vec<Vec<RichLine>> = Vec::new();
        let mut rest = lines;
        for &k in cuts.iter().rev() {
            parts.push(rest.split_off(k));
        }
        parts.push(rest);
        for lines in parts.into_iter().rev() {
            let bbox = lines.iter().skip(1).fold(lines[0].bbox, |a, l| a.union(&l.bbox));
            out.push(Unit { kind: UnitKind::Text, bbox, lines, class, group, refs: refs::Ref::No });
        }
    }
    out
}

fn split_paragraphs(units: Vec<Unit>, body: f32) -> Vec<Unit> {
    let mut out: Vec<Unit> = Vec::with_capacity(units.len());
    for u in units {
        if u.kind != UnitKind::Text || u.lines.len() < 4 || matches!(u.class, Some(strata_ocr::layout::TABLE | PICTURE | CAPTION)) {
            out.push(u);
            continue;
        }
        // The usual left edge: the most common start of the unit's lines, from their first
        // ink (a Japanese paragraph is indented by an ideographic space whose glyph box
        // starts at the edge).
        let mut starts: Vec<f32> = u.lines.iter().map(|l| ink_box(l).x0).collect();
        starts.sort_by(f32::total_cmp);
        let edge = starts
            .iter()
            .copied()
            .max_by_key(|&x| starts.iter().filter(|&&y| (y - x).abs() < body * 0.3).count())
            .unwrap_or(u.bbox.x0);
        let right = u.lines.iter().map(|l| l.bbox.x1).fold(f32::NEG_INFINITY, f32::max);
        let mut cuts: Vec<usize> = Vec::new();
        for k in 1..u.lines.len() {
            let (prev, l) = (&u.lines[k - 1], &u.lines[k]);
            let x0 = ink_box(l).x0;
            let indented = x0 - edge > body * 0.6 && x0 - edge < body * 4.0;
            // An indent typed as a blank (an ideographic space before the first ink, in a
            // box at the edge) opens a paragraph even after a sentence that filled its line.
            let typed = indented && l.bbox.x0 - edge < body * 0.3;
            let short = (prev.bbox.x1 < right - body * 1.5 || typed) && ends_sentence(&prev.text());
            let below = l.bbox.y0 >= prev.bbox.y0 + prev.bbox.height() * 0.5;
            if short && indented && below {
                cuts.push(k);
            }
        }
        if cuts.is_empty() {
            out.push(u);
            continue;
        }
        let Unit { lines, class, group, .. } = u;
        let mut rest = lines;
        for &k in cuts.iter().rev() {
            let tail = rest.split_off(k);
            let bbox = tail.iter().skip(1).fold(tail[0].bbox, |a, l| a.union(&l.bbox));
            out.push(Unit { kind: UnitKind::Text, bbox, lines: tail, class, group, refs: refs::Ref::No });
        }
        let bbox = rest.iter().skip(1).fold(rest[0].bbox, |a, l| a.union(&l.bbox));
        out.push(Unit { kind: UnitKind::Text, bbox, lines: rest, class, group, refs: refs::Ref::No });
        // (Pushed last part first: put the pieces of this unit back in reading order.)
        let n = cuts.len() + 1;
        let len = out.len();
        out[len - n..].reverse();
    }
    out
}

/// One-line units that sit side by side on one baseline, in the same type,
/// closer than a gutter: the pieces of one line that something between them
/// (an ORCID or e-mail icon, a drawn mark) cut apart. Joined left to right,
/// before the reading order could take the gaps for columns.
fn stitch_rows(units: Vec<Unit>) -> Vec<Unit> {
    let single = |u: &Unit| u.kind == UnitKind::Text && u.lines.len() == 1 && !matches!(u.class, Some(TITLE | SECTION_HEADER | strata_ocr::layout::TABLE | PICTURE));
    let mut slots: Vec<Option<Unit>> = units.into_iter().map(Some).collect();
    let mut order: Vec<usize> = (0..slots.len()).filter(|&i| slots[i].as_ref().is_some_and(single)).collect();
    order.sort_by(|&a, &b| {
        let (ua, ub) = (slots[a].as_ref().unwrap(), slots[b].as_ref().unwrap());
        ua.bbox.x0.total_cmp(&ub.bbox.x0)
    });
    for &i in &order {
        let Some(u) = slots[i].take() else { continue };
        let size = u.size();
        let line = u.lines[0].bbox;
        // The unit this one continues: the nearest one-line unit ending just left of it.
        let target = (0..slots.len()).filter(|&k| slots[k].as_ref().is_some_and(single)).find(|&k| {
            let o = slots[k].as_ref().unwrap();
            let ob = o.lines.last().unwrap().bbox;
            let gap = line.x0 - ob.x1;
            (o.size() - size).abs() <= size.max(o.size()) * 0.05
                && (ob.y1 - line.y1).abs() < size * 0.25
                && gap > -1.0
                && gap < size * 1.3
        });
        match target {
            Some(k) => {
                let o = slots[k].as_mut().unwrap();
                let mut line = u.lines.into_iter().next().unwrap();
                let last = o.lines.last_mut().unwrap();
                if let Some(c) = last.chars.last().copied()
                    && c.c != ' '
                {
                    last.chars.push(crate::rich::RichChar { c: ' ', bbox: RectF { x0: c.bbox.x1, x1: line.bbox.x0, ..c.bbox }, ..c });
                }
                last.bbox = last.bbox.union(&line.bbox);
                last.chars.append(&mut line.chars);
                o.bbox = o.bbox.union(&u.bbox);
            }
            None => slots[i] = Some(u),
        }
    }
    slots.into_iter().flatten().collect()
}

/// The pieces of one visual line joined into one line (horizontal text):
/// consecutive lines of a row that sit side by side, closer than a word space
/// or two (a gap wider than half an em is a column gutter or a tab stop,
/// unless one side is a short fragment such as a superscript or a number). A
/// space goes between them where the gap is a word space.
fn join_rows(lines: Vec<RichLine>) -> Vec<RichLine> {
    let mut out: Vec<RichLine> = Vec::with_capacity(lines.len());
    for l in lines {
        if let Some(prev) = out.last_mut()
            && !prev.vertical
            && !l.vertical
            && prev.dir[1].abs() < 0.1
            && l.dir[1].abs() < 0.1
            && l.bbox.y1.min(prev.bbox.y1) - l.bbox.y0.max(prev.bbox.y0) >= 0.5 * l.bbox.height().min(prev.bbox.height())
            && l.bbox.x0 >= prev.bbox.x1 - 1.0
            && {
                let em = line_size(&l).max(line_size(prev));
                let gap = l.bbox.x0 - prev.bbox.x1;
                let short = |x: &RichLine| x.chars.iter().filter(|c| !c.c.is_whitespace()).count() <= 3;
                gap < em * 0.6 || ((short(&l) || short(prev)) && gap < em * 1.5)
            }
        {
            let em = line_size(&l).max(line_size(prev));
            let gap = l.bbox.x0 - prev.bbox.x1;
            let spaced = prev.chars.last().is_some_and(|c| c.c == ' ') || l.chars.first().is_some_and(|c| c.c == ' ');
            if gap > em * 0.15 && !spaced
                && let Some(last) = prev.chars.last().copied()
            {
                let mut sp = last;
                sp.c = ' ';
                sp.bbox.x0 = prev.bbox.x1;
                sp.bbox.x1 = l.bbox.x0;
                prev.chars.push(sp);
            }
            prev.bbox = prev.bbox.union(&l.bbox);
            prev.chars.extend(l.chars);
            prev.joined = l.joined;
            continue;
        }
        out.push(l);
    }
    out
}

/// Lines of one block that play different parts (heading, caption, figure text,
/// running text) become separate units.
fn role(c: usize) -> u8 {
    match c {
        TITLE | SECTION_HEADER => 1,
        CAPTION => 2,
        PICTURE => 3,
        _ => 0,
    }
}

/// Merge vector blocks into clusters; clusters that look like drawings (not just
/// table rules or underlines) become figure candidates.
fn vector_figures(blocks: &[RichBlock], page_area: f32) -> Vec<RectF> {
    let vectors = blocks.iter().filter(|b| matches!(b, RichBlock::Vector { .. })).count();
    if vectors > 3000 {
        return vector_figures_grid(blocks, page_area);
    }
    let mut clusters: Vec<(RectF, usize, usize)> = Vec::new(); // bbox, members, non-line members
    for b in blocks {
        let RichBlock::Vector { bbox } = b else { continue };
        let thin = bbox.width() < 1.5 || bbox.height() < 1.5;
        let grown = RectF { x0: bbox.x0 - 4.0, y0: bbox.y0 - 4.0, x1: bbox.x1 + 4.0, y1: bbox.y1 + 4.0 };
        match clusters.iter_mut().find(|c| overlap_frac(&grown, &c.0) > 0.0) {
            Some(c) => {
                c.0 = union(c.0, *bbox);
                c.1 += 1;
                c.2 += (!thin) as usize;
            }
            None => clusters.push((*bbox, 1, (!thin) as usize)),
        }
    }
    // One more pass merging overlapping clusters.
    let mut merged: Vec<(RectF, usize, usize)> = Vec::new();
    for c in clusters {
        match merged.iter_mut().find(|m| overlap_frac(&c.0, &m.0) > 0.0 || overlap_frac(&m.0, &c.0) > 0.0) {
            Some(m) => {
                m.0 = union(m.0, c.0);
                m.1 += c.1;
                m.2 += c.2;
            }
            None => merged.push(c),
        }
    }
    merged
        .into_iter()
        .filter(|(r, n, shapes)| {
            let area = r.width() * r.height();
            area > page_area * 0.02 && *shapes >= 3 && *n >= 5 && area < page_area * 0.9
        })
        .map(|c| c.0)
        .collect()
}

/// `vector_figures` for pages of many thousands of drawings (detailed maps):
/// drawings mark the cells of an 8 pt grid they cover, and connected cells
/// form the clusters, in time linear in the number of drawings.
fn vector_figures_grid(blocks: &[RichBlock], page_area: f32) -> Vec<RectF> {
    const CELL: f32 = 8.0;
    let rects: Vec<RectF> = blocks.iter().filter_map(|b| if let RichBlock::Vector { bbox } = b { Some(*bbox) } else { None }).collect();
    let (mut x0, mut y0, mut x1, mut y1) = (f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
    for r in &rects {
        (x0, y0, x1, y1) = (x0.min(r.x0), y0.min(r.y0), x1.max(r.x1), y1.max(r.y1));
    }
    let cols = (((x1 - x0) / CELL).ceil() as usize + 1).min(2000);
    let rows = (((y1 - y0) / CELL).ceil() as usize + 1).min(2000);
    let cell = |x: f32, y: f32| (((x - x0) / CELL) as usize).min(cols - 1) + (((y - y0) / CELL) as usize).min(rows - 1) * cols;
    let mut marked = vec![false; cols * rows];
    for r in &rects {
        let (c0, r0) = ((((r.x0 - x0) / CELL) as usize).min(cols - 1), (((r.y0 - y0) / CELL) as usize).min(rows - 1));
        let (c1, r1) = ((((r.x1 - x0) / CELL) as usize).min(cols - 1), (((r.y1 - y0) / CELL) as usize).min(rows - 1));
        for row in r0..=r1 {
            for col in c0..=c1 {
                marked[col + row * cols] = true;
            }
        }
    }
    // Connected components of marked cells (8-neighbourhood: a gap under a cell joins).
    let mut comp = vec![usize::MAX; cols * rows];
    let mut n = 0;
    let mut stack = Vec::new();
    for start in 0..cols * rows {
        if !marked[start] || comp[start] != usize::MAX {
            continue;
        }
        comp[start] = n;
        stack.push(start);
        while let Some(k) = stack.pop() {
            let (c, r) = ((k % cols) as i64, (k / cols) as i64);
            for dr in -1..=1i64 {
                for dc in -1..=1i64 {
                    let (nc, nr) = (c + dc, r + dr);
                    if nc < 0 || nr < 0 || nc >= cols as i64 || nr >= rows as i64 {
                        continue;
                    }
                    let j = nc as usize + nr as usize * cols;
                    if marked[j] && comp[j] == usize::MAX {
                        comp[j] = n;
                        stack.push(j);
                    }
                }
            }
        }
        n += 1;
    }
    let mut clusters: Vec<(Option<RectF>, usize, usize)> = vec![(None, 0, 0); n];
    for r in &rects {
        let k = comp[cell((r.x0 + r.x1) / 2.0, (r.y0 + r.y1) / 2.0)];
        if k == usize::MAX {
            continue;
        }
        let c = &mut clusters[k];
        c.0 = Some(c.0.map_or(*r, |b| b.union(r)));
        c.1 += 1;
        c.2 += (r.width() >= 1.5 && r.height() >= 1.5) as usize;
    }
    clusters
        .into_iter()
        .filter_map(|(r, n, shapes)| {
            let r = r?;
            let area = r.width() * r.height();
            (area > page_area * 0.02 && shapes >= 3 && n >= 5 && area < page_area * 0.9).then_some(r)
        })
        .collect()
}

/// Line numbers of a manuscript (review copies, discussion papers): a column of
/// short number-only blocks at the same x. Returns their indices among `units`.
fn line_number_column(units: &[Unit], body: f32) -> Vec<usize> {
    let numbers: Vec<usize> = units
        .iter()
        .enumerate()
        .filter(|(_, u)| {
            let t = u.text();
            let t = t.trim();
            u.kind == UnitKind::Text && u.lines.len() == 1 && (1..=4).contains(&t.len()) && t.chars().all(|c| c.is_ascii_digit()) && u.bbox.width() < body * 2.5
        })
        .map(|(i, _)| i)
        .collect();
    // Group by right edge (numbers are right-aligned).
    let mut groups: Vec<(f32, Vec<usize>)> = Vec::new();
    for &i in &numbers {
        let x = units[i].bbox.x1;
        match groups.iter_mut().find(|g| (g.0 - x).abs() < 3.0) {
            Some(g) => g.1.push(i),
            None => groups.push((x, vec![i])),
        }
    }
    // In the margin, left or right of all other text (a column of a table is not).
    let others: Vec<RectF> = units.iter().enumerate().filter(|(i, u)| u.kind == UnitKind::Text && !numbers.contains(i)).map(|(_, u)| u.bbox).collect();
    // Nearly all other text (running heads aside) lies on one side of the column.
    let one_side = |x0: f32, x1: f32| {
        let left = others.iter().filter(|b| b.x0 < x1 - 1.0).count();
        let right = others.iter().filter(|b| b.x1 > x0 + 1.0).count();
        left * 10 <= others.len() || right * 10 <= others.len()
    };
    // Line numbers count up in steps of 1, 5 or 10 (a column of table values does not).
    let counts_up = |g: &[usize]| {
        let mut v: Vec<(f32, u32)> = g.iter().filter_map(|&i| units[i].text().trim().parse::<u32>().ok().map(|n| (units[i].bbox.y0, n))).collect();
        v.sort_by(|a, b| a.0.total_cmp(&b.0));
        let steps: Vec<i64> = v.windows(2).map(|w| w[1].1 as i64 - w[0].1 as i64).collect();
        let regular = steps.iter().filter(|&&d| matches!(d, 1 | 2 | 5 | 10)).count();
        !steps.is_empty() && regular * 10 >= steps.len() * 7
    };
    groups
        .into_iter()
        .filter(|g| g.1.len() >= 8 && counts_up(&g.1) && one_side(g.1.iter().map(|&i| units[i].bbox.x0).fold(f32::INFINITY, f32::min), g.0))
        .flat_map(|g| g.1)
        .collect()
}

/// Text and figure units of a page, and whether the page is a line-numbered
/// manuscript (then usually double-spaced).
fn page_units(p: &PageData, body: f32, repeated: &HashMap<String, usize>, n_pages: usize, opts: &ReflowOptions, vertical: bool) -> (Vec<Unit>, bool) {
    let h = p.rich.height;
    let w = p.rich.width;
    let threshold = (n_pages as f32 * 0.25).ceil().max(2.0) as usize;
    let mut units: Vec<Unit> = Vec::new();
    let page_area = w * h;
    let text_chars: usize = p
        .rich
        .blocks
        .iter()
        .map(|b| match b {
            RichBlock::Text { lines, .. } => lines.iter().map(|l| l.chars.len()).sum(),
            _ => 0,
        })
        .sum();
    // Page-wide image strips, several of them, adding up to most of the page height:
    // a scan in bands. (One large image is a figure.)
    let banded = {
        let strips: Vec<f32> = p
            .rich
            .blocks
            .iter()
            .filter_map(|b| match b {
                RichBlock::Image { bbox } if bbox.width() > w * 0.75 => Some(bbox.height()),
                _ => None,
            })
            .collect();
        strips.len() >= 3 && strips.iter().sum::<f32>() > h * 0.5
    };
    // Lines of the margin bands with their text length and whether they repeat.
    let margin_lines: Vec<(RectF, usize, bool)> = p
        .rich
        .blocks
        .iter()
        .flat_map(|b| match b {
            RichBlock::Text { lines, .. } => lines.iter().collect::<Vec<_>>(),
            _ => Vec::new(),
        })
        .filter(|l| l.bbox.y1 < h * 0.15 || l.bbox.y0 > h * 0.85)
        .map(|l| {
            let t = l.text();
            (l.bbox, t.trim().chars().count(), repeated.get(&digits_key(&t)).copied().unwrap_or(0) >= threshold)
        })
        .collect();
    // Vertical pages: the top and bottom of the columns of running text. A short
    // horizontal line beyond them, in a margin band, is a running head or a page
    // number, even where OCR spells it differently from page to page.
    let (col_top, col_bottom) = {
        let cols = p.rich.blocks.iter().flat_map(|b| match b {
            RichBlock::Text { lines, .. } => lines.iter().filter(|l| l.vertical && l.chars.len() >= 5).collect::<Vec<_>>(),
            _ => Vec::new(),
        });
        cols.fold((f32::INFINITY, f32::NEG_INFINITY), |(t, b), l| (t.min(l.bbox.y0), b.max(l.bbox.y1)))
    };
    let vertical_margin = |l: &RichLine| {
        let head = !l.vertical
            && l.chars.len() <= 40
            && ((l.bbox.y1 <= col_top + 1.0 && l.bbox.y1 < h * 0.15) || (l.bbox.y0 >= col_bottom - 1.0 && l.bbox.y0 > h * 0.85));
        // A page number, which OCR may read as a short column ("144" as "14、").
        let digits = l.chars.iter().filter(|c| c.c.is_ascii_digit() || ('０'..='９').contains(&c.c)).count();
        let number = l.chars.len() <= 5
            && digits * 2 >= l.chars.len()
            && ((l.bbox.y0 < col_top - 2.0 && l.bbox.y1 < h * 0.15) || (l.bbox.y1 > col_bottom + 2.0 && l.bbox.y0 > h * 0.85));
        vertical && col_top < col_bottom && (head || number)
    };
    // A running head stands alone in its band (a page number or another running
    // head beside it at most); a repeated fragment inside running text does not.
    let alone_in_band = |b: &RectF| {
        !margin_lines.iter().any(|(o, len, rep)| {
            let v = o.y1.min(b.y1) - o.y0.max(b.y0);
            (o.x0 - b.x0).abs() + (o.y0 - b.y0).abs() > 0.5 && v > 0.5 * o.height().min(b.height()) && *len > 8 && !rep
        })
    };
    for b in &p.rich.blocks {
        match b {
            RichBlock::Text { lines, .. } => {
                let kept: Vec<(RichLine, Option<(usize, usize)>)> = lines
                    .iter()
                    .map(|l| (l, line_class(&p.layout, l)))
                    .filter(|(l, class)| {
                        // Running heads and page numbers found by the layout model. (On the
                        // first page the model takes a title set near the top for a running
                        // head: a line larger than the body text stays unless it repeats.)
                        if opts.strip_headers && matches!(class, Some((PAGE_HEADER | PAGE_FOOTER, _))) && (l.bbox.y1 < h * 0.15 || l.bbox.y0 > h * 0.85) {
                            // (Japanese journals run the title as the head of every page.)
                            let title_like = p.page == 0 && line_size(l) > body * 1.08;
                            if !title_like {
                                drops::line(p.page, "layout-page-header-footer", l);
                                return false;
                            }
                        }
                        if opts.strip_headers && vertical_margin(l) {
                            drops::line(p.page, "vertical-margin", l);
                            return false;
                        }
                        if opts.strip_headers && (l.bbox.y1 < h * 0.15 || l.bbox.y0 > h * 0.85) {
                            let t = l.text();
                            let k = digits_key(&t);
                            // (On the first page, the title itself is what the running
                            // heads of the other pages repeat: a line larger than the body
                            // text there stays.)
                            if repeated.get(&k).copied().unwrap_or(0) >= threshold && n_pages > 1 && k.chars().filter(|&c| c != '#').count() >= 3 && alone_in_band(&l.bbox) && !(p.page == 0 && line_size(l) > body * 1.08) {
                                drops::line(p.page, "running-head", l);
                                return false;
                            }
                            // Lone page numbers in the margins.
                            // (Wider bands on a scan, whose margins hold "- 623 -" a little in.)
                            let band = if p.scan { 0.12 } else { 0.09 };
                            let margin = l.bbox.y1 < h * band || l.bbox.y0 > h * (1.0 - band);
                            if margin && t.trim().chars().all(|c| c.is_ascii_digit() || matches!(c, '-' | '—' | '－' | '―' | '−' | 'ー' | '–') || c.is_whitespace()) {
                                drops::line(p.page, "page-number", l);
                                return false;
                            }
                        }
                        // A page number in the side margin of a scan (a page set sideways).
                        if opts.strip_headers
                            && p.scan
                            && (l.bbox.x1 < w * 0.1 || l.bbox.x0 > w * 0.9)
                            && l.chars.iter().any(|c| c.c.is_ascii_digit())
                            && l.text().trim().chars().all(|c| c.is_ascii_digit() || matches!(c, '-' | '—' | '－' | '―' | '−' | 'ー' | '–') || c.is_whitespace())
                        {
                            drops::line(p.page, "side-page-number", l);
                            return false;
                        }
                        // Rotated text (margin stamps such as arXiv identifiers).
                        if !l.vertical && l.dir[1].abs() > 0.5 {
                            drops::line(p.page, "rotated-text", l);
                            return false;
                        }
                        if opts.drop_ruby && line_size(l) < body * 0.6 && l.chars.iter().all(|c| matches!(c.c as u32, 0x3040..=0x30FF) || c.c.is_whitespace()) {
                            drops::line(p.page, "ruby", l);
                            return false;
                        }
                        let _ = vertical;
                        true
                    })
                    .map(|(l, c)| {
                        let mut l = l.clone();
                        // Ruby set above the text of a horizontal line goes too (unless kept).
                        if opts.drop_ruby
                            && !l.vertical
                            && let Some(chars) = chars::without_ruby(&l.chars)
                        {
                            l.chars = chars;
                        }
                        (l, c)
                    })
                    .collect();
                // Split where the layout role or region changes (the extractor's blocks
                // can run from one paragraph or reference entry into the next); lines
                // without a class go with the previous ones. Blocks of one region are
                // joined again by `merge_regions`.
                let split_groups = std::env::var("STRATA_NO_GROUP_SPLIT").is_err();
                let mut runs: Vec<Vec<(RichLine, Option<(usize, usize)>)>> = Vec::new();
                let mut cur_role: Option<u8> = None;
                let mut cur_group: Option<usize> = None;
                let mut prev_size: Option<f32> = None;
                for (l, c) in kept {
                    let r = c.map(|(c, _)| role(c));
                    let g = c.map(|(_, g)| g);
                    let same_group = !split_groups || g.is_none() || cur_group.is_none_or(|cg| Some(cg) == g);
                    if g.is_some() {
                        cur_group = g;
                    }
                    // A change of type size (a title over its authors, a heading over
                    // its paragraph) ends a run; OCR sizes are estimates.
                    let ls = line_size(&l);
                    let same_size = p.scan || prev_size.is_none_or(|ps| (ls - ps).abs() <= ps.max(ls) * 0.25);
                    prev_size = Some(ls);
                    match (runs.last_mut(), r) {
                        (Some(run), Some(r)) if cur_role.is_none_or(|cr| cr == r) && same_group && same_size => {
                            cur_role = Some(r);
                            run.push((l, c));
                        }
                        (Some(run), None) if same_size => run.push((l, c)),
                        _ => {
                            cur_role = r;
                            runs.push(vec![(l, c)]);
                        }
                    }
                }
                for run in runs {
                    // Whitespace-only blocks (spacing in manuscripts) would become empty
                    // paragraphs that stop paragraph joining.
                    if run.iter().any(|(l, _)| l.chars.iter().any(|c| !c.c.is_whitespace())) {
                        let bbox = run.iter().skip(1).fold(run[0].0.bbox, |a, (l, _)| a.union(&l.bbox));
                        let cg = majority_class(&run);
                        units.push(Unit { kind: UnitKind::Text, bbox, lines: run.into_iter().map(|(l, _)| l).collect(), class: cg.map(|c| c.0), group: cg.map(|c| c.1), refs: refs::Ref::No });
                    }
                }
            }
            RichBlock::Image { bbox } => {
                // A page-sized image under a text layer is the scan of an OCRed page; so
                // are page-wide strips that together cover the page (scans stored in
                // bands): each strip would otherwise become a figure of a few text lines.
                let background = text_chars > 100 && (bbox.width() * bbox.height() > page_area * 0.7 || (banded && bbox.width() > w * 0.75));
                if !background && bbox.width() * bbox.height() > page_area * 0.005 {
                    units.push(Unit { kind: UnitKind::Figure, bbox: *bbox, lines: Vec::new(), class: None, group: None, refs: refs::Ref::No });
                }
            }
            _ => {}
        }
    }
    // Line numbers go first: a region can hold them (the layout lines of some
    // manuscripts start with the number), and merged into text they would stay.
    let numbers = line_number_column(&units, body);
    let manuscript = !numbers.is_empty();
    let mut k = 0;
    units.retain(|u| {
        k += 1;
        let number = numbers.contains(&(k - 1));
        if number {
            drops::unit(p.page, "line-numbers", "", u);
        }
        !number
    });
    let mut units = merge_regions(units, p.ocr);
    if !vertical {
        for u in units.iter_mut().filter(|u| u.kind == UnitKind::Text && u.class != Some(strata_ocr::layout::TABLE)) {
            u.lines = join_rows(std::mem::take(&mut u.lines));
        }
        units = stitch_rows(units);
        units = attach_drop_caps(units, body);
        units = split_paragraphs(units, body);
    } else {
        units = split_vertical_paragraphs(units, body);
    }
    for r in vector_figures(&p.rich.blocks, page_area) {
        units.push(Unit { kind: UnitKind::Figure, bbox: r, lines: Vec::new(), class: None, group: None, refs: refs::Ref::No });
    }
    // Merge overlapping figures; absorb labels inside figures.
    let mut figs: Vec<RectF> = Vec::new();
    for u in units.iter().filter(|u| u.kind == UnitKind::Figure) {
        match figs.iter_mut().find(|f| overlap_frac(&u.bbox, f) > 0.3 || overlap_frac(f, &u.bbox) > 0.3) {
            Some(f) => *f = f.union(&u.bbox),
            None => figs.push(u.bbox),
        }
    }
    let mut texts: Vec<Option<Unit>> = units.into_iter().filter(|u| u.kind == UnitKind::Text).map(Some).collect();
    // A "figure" holding paragraphs of running text is a page decoration (a
    // frame, a coloured box, a background drawing), not a figure.
    // A stamp of rotated text in the margin ("Accepted Article" down the side of
    // every page of a manuscript) is a tall strip of turned text, not a figure.
    let stamp = |f: &RectF| {
        let turned: usize = p
            .rich
            .blocks
            .iter()
            .filter_map(|b| if let RichBlock::Text { lines, .. } = b { Some(lines) } else { None })
            .flatten()
            .filter(|l| !l.vertical && l.dir[1].abs() > 0.5 && overlap_frac(&l.bbox, f) > 0.8)
            .map(|l| l.chars.len())
            .sum();
        turned >= 12 && f.height() > f.width() * 3.0 && (f.x1 < w * 0.2 || f.x0 > w * 0.8)
    };
    // An image that running text is set across (a watermark image under the text,
    // "Accepted Article" down the margin) lies behind the page, not on it.
    let watermark = |f: &RectF| {
        texts
            .iter()
            .flatten()
            .filter(|u| u.lines.len() >= 2 && u.bbox.x0 < f.x1 - 5.0 && u.bbox.x1 > f.x1 + 40.0 && u.bbox.y0 < f.y1 && u.bbox.y1 > f.y0 && overlap_frac(&u.bbox, f) < 0.8)
            .count()
            >= 2
    };
    // A framed box of text (an article-info or keywords box): several lines of words,
    // no raster image: text, not a figure.
    let text_box = |f: &RectF| {
        let lines: Vec<&RichLine> = p
            .rich
            .blocks
            .iter()
            .filter_map(|b| if let RichBlock::Text { lines, .. } = b { Some(lines) } else { None })
            .flatten()
            .filter(|l| overlap_frac(&l.bbox, f) > 0.8 && l.chars.len() >= 3)
            .collect();
        let wordy = lines.iter().filter(|l| l.text().split_whitespace().count() >= 3).count();
        let image_inside = p.rich.blocks.iter().any(|b| matches!(b, RichBlock::Image { bbox } if overlap_frac(bbox, f) > 0.3));
        lines.len() >= 4 && wordy * 10 >= lines.len() * 7 && !image_inside
    };
    figs.retain(|f| {
        let prose: usize = texts
            .iter()
            .flatten()
            .filter(|u| overlap_frac(&u.bbox, f) > 0.8 && u.lines.len() >= 3 && (u.size() - body).abs() < body * 0.25 && caption_kind(&u.text()).is_none())
            .map(|u| u.chars())
            .sum();
        prose < 400 && !stamp(f) && !watermark(f) && !text_box(f)
    });
    // Labels around a figure (axis ticks, legends, panel letters, a chart title)
    // lie just outside the drawing: take short blocks within a few lines of it
    // into the figure, growing it so that chained labels follow, and so that
    // the figure image shows them. Captions and headings stay text.
    let label_like = |u: &Unit| {
        // The layout model knows figure text from running text.
        if let Some(c) = u.class {
            return c == PICTURE;
        }
        let t = u.text();
        let n = t.chars().count();
        // A heading next to a figure ("Attention Visualizations" above a chart) is
        // larger than body text, or bold words at body size; panel letters and
        // legend titles are smaller or single letters.
        let size = u.size();
        let bold = u.frac(|c| c.bold || p.rich.fonts.get(c.font as usize).is_some_and(font_bold));
        let words = t.split_whitespace().filter(|w| w.chars().filter(|c| c.is_alphabetic()).count() >= 3).count();
        let heading_like = words >= 2 && (size >= body * 1.1 || (bold >= 0.8 && size >= body * 0.95));
        !heading_like
            && caption_kind(&t).is_none()
            && numbered_heading_depth(&t).is_none()
            && ((u.lines.len() <= 2 && n <= 60) || (size < body * 0.9 && u.lines.len() <= 6 && n <= 200))
    };
    let margin = body * 2.5;
    for _ in 0..4 {
        let mut grew = false;
        for slot in texts.iter_mut() {
            let Some(u) = slot else { continue };
            if !label_like(u) {
                continue;
            }
            if let Some(f) = figs.iter_mut().find(|f| {
                let near = RectF { x0: f.x0 - margin, y0: f.y0 - margin, x1: f.x1 + margin, y1: f.y1 + margin };
                overlap_frac(&u.bbox, &near) > 0.8
            }) {
                *f = f.union(&u.bbox);
                drops::unit(p.page, "figure-label", "", u);
                *slot = None;
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    // Figure text (per the layout model) away from every figure found above
    // belongs to a drawing the clustering missed: the text and the vector
    // graphics around it make a figure.
    let grow = |r: &RectF| RectF { x0: r.x0 - margin, y0: r.y0 - margin, x1: r.x1 + margin, y1: r.y1 + margin };
    let mut clusters: Vec<(RectF, Vec<usize>)> = Vec::new();
    // A line of running text the model put into a picture stays text.
    let prose_line = |u: &Unit| {
        let t = u.text();
        t.split_whitespace().count() >= 8 && prose_like(&t)
    };
    for (i, slot) in texts.iter().enumerate() {
        if let Some(u) = slot
            && u.class == Some(PICTURE)
            && !prose_line(u)
        {
            match clusters.iter_mut().find(|c| overlap_frac(&u.bbox, &grow(&c.0)) > 0.0) {
                Some(c) => {
                    c.0 = c.0.union(&u.bbox);
                    c.1.push(i);
                }
                None => clusters.push((u.bbox, vec![i])),
            }
        }
    }
    for (mut region, members) in clusters {
        let mut graphics = 0;
        for _ in 0..3 {
            let near = grow(&region);
            for b in &p.rich.blocks {
                if let RichBlock::Vector { bbox } | RichBlock::Image { bbox } = b
                    && overlap_frac(bbox, &near) > 0.5
                    && overlap_frac(bbox, &region) < 1.0
                    && bbox.width() * bbox.height() < page_area * 0.5
                {
                    region = region.union(bbox);
                    graphics += 1;
                }
            }
        }
        // Drawings around the text, several labels together, or a scan (the
        // drawing is in the page image): a figure.
        if graphics >= 1 || members.len() >= 3 || p.scan {
            for i in members {
                if let Some(u) = &texts[i] {
                    drops::unit(p.page, "figure-text", "", u);
                }
                texts[i] = None;
            }
            figs.push(region);
        }
    }
    // A figure caption with no figure next to it: the figure is the space above
    // it, up to the running text (or the top of the page), across the caption's
    // width, if drawings (or, on a scan, the page image) fill it. Its labels go
    // with it.
    let prose_block = |u: &Unit| u.lines.len() >= 2 && (prose_like(&u.text()) || ((u.size() - body).abs() < body * 0.1 && !p.scan)) && caption_kind(&u.text()).is_none();
    let heading_block = |u: &Unit| {
        let t = u.text();
        u.lines.len() <= 3 && (matches!(u.class, Some(TITLE | SECTION_HEADER)) || u.size() >= body * 1.1 || heading_number(&t).is_some() || caps_heading(&t))
    };
    let caption_boxes: Vec<RectF> = texts.iter().flatten().filter(|u| caption_kind(&u.text()) == Some(false)).map(|u| u.bbox).collect();
    for cb in caption_boxes {
        if std::env::var("STRATA_NO_CAPFIG").is_ok() {
            break;
        }
        let near_figure = figs.iter().any(|f| {
            let h = f.x1.min(cb.x1) - f.x0.max(cb.x0);
            let v = f.y1.min(cb.y1) - f.y0.max(cb.y0);
            (h > 0.0 && (cb.y0 - f.y1).abs().min((f.y0 - cb.y1).abs()) < body * 4.0) || (v > 0.0 && (cb.x0 - f.x1).abs().min((f.x0 - cb.x1).abs()) < body * 4.0)
        });
        if near_figure {
            continue;
        }
        // (The running head is drawn on the page whether or not it is text here:
        // the figure starts below it.)
        let head_floor = margin_lines.iter().filter(|(b, _, rep)| *rep && b.y1 < h * 0.15 && b.y1 < cb.y0).map(|(b, _, _)| b.y1 + 2.0).fold(h * 0.06, f32::max);
        let top = texts
            .iter()
            .flatten()
            .filter(|u| u.bbox.y1 <= cb.y0 + 1.0 && u.bbox.x0 < cb.x1 && u.bbox.x1 > cb.x0 && (prose_block(u) || heading_block(u) || caption_kind(&u.text()).is_some()))
            .map(|u| u.bbox.y1)
            .fold(head_floor, f32::max);
        let region = RectF { x0: cb.x0, y0: top + 2.0, x1: cb.x1, y1: cb.y0 - 2.0 };
        if region.height() < (body * 4.0).max(40.0) {
            continue;
        }
        let drawn = p.scan
            || p.rich.blocks.iter().any(|b| matches!(b, RichBlock::Vector { bbox } | RichBlock::Image { bbox } if overlap_frac(bbox, &region) > 0.5 && bbox.width() * bbox.height() < page_area * 0.7));
        if drawn {
            // Grow sideways to the drawings that stick out of the caption's width.
            let mut r = region;
            for b in &p.rich.blocks {
                if let RichBlock::Vector { bbox } | RichBlock::Image { bbox } = b
                    && overlap_frac(bbox, &region) > 0.3
                    && bbox.width() * bbox.height() < page_area * 0.7
                {
                    r = r.union(&RectF { x0: bbox.x0, y0: r.y0, x1: bbox.x1, y1: r.y1 });
                }
            }
            figs.push(r);
        }
    }
    let mut out: Vec<Unit> = Vec::new();
    for u in texts.into_iter().flatten() {
        let inside = figs.iter().any(|f| overlap_frac(&u.bbox, f) > 0.8);
        // Running text survives inside a figure's box (on a scan, sizes vary).
        let bodyish = (u.lines.len() >= 3 && (u.size() - body).abs() < body * 0.1) || (prose_like(&u.text()) && u.text().split_whitespace().count() >= 8);
        if inside && !bodyish {
            drops::unit(p.page, "inside-figure", "", &u);
            continue;
        }
        out.push(u);
    }
    // Section numbers set apart from their titles ("1.4" | "Characteristics of…")
    // would be read as a column of their own: join each to the title on its line.
    let mut k = 0;
    while k < out.len() {
        let t = out[k].text();
        let t = t.trim();
        let number = out[k].lines.len() == 1 && !t.is_empty() && t.len() <= 12 && t.chars().all(|c| c.is_ascii_digit() || c == '.') && t.contains(|c: char| c.is_ascii_digit());
        let nb = out[k].bbox;
        let title = number
            .then(|| {
                out.iter().position(|o| {
                    // Only a heading's number: table cells are numbers next to text too.
                    let heading = match (o.class, out[k].class) {
                        (Some(c), _) => matches!(c, TITLE | SECTION_HEADER),
                        (None, None) => o.lines.len() <= 2 && t.contains('.'),
                        (None, Some(_)) => false,
                    };
                    let first = o.lines.first().map(|l| l.bbox);
                    heading && first.is_some_and(|f| {
                        let overlap = f.y1.min(nb.y1) - f.y0.max(nb.y0);
                        overlap > nb.height().min(f.height()) * 0.5 && f.x0 >= nb.x1 - 1.0 && f.x0 - nb.x1 < body * 4.0
                    })
                })
            })
            .flatten();
        match title {
            Some(j) if j != k => {
                let num = out.remove(k);
                drops::unit(p.page, "number-joined-to-heading", "", &num);
                let j = if j > k { j - 1 } else { j };
                let o = &mut out[j];
                o.bbox = o.bbox.union(&num.bbox);
                let mut lines = num.lines;
                lines.append(&mut o.lines);
                o.lines = lines;
                if o.class.is_none() {
                    o.class = num.class;
                }
            }
            _ => k += 1,
        }
    }
    // Figures found by different means overlap (the panels of a figure and the
    // drawing around them): one figure each.
    // Panels stacked one above the other with nothing but a narrow gap between
    // them are one figure too.
    let stacked = |a: &RectF, b: &RectF| {
        let h_overlap = a.x1.min(b.x1) - a.x0.max(b.x0);
        let (top, bottom) = if a.y0 <= b.y0 { (a, b) } else { (b, a) };
        let gap = bottom.y0 - top.y1;
        let band = RectF { x0: a.x0.max(b.x0), y0: top.y1, x1: a.x1.min(b.x1), y1: bottom.y0 };
        h_overlap > 0.6 * a.width().min(b.width())
            && gap < body * 1.5
            && !out.iter().any(|u| u.bbox.x0 < band.x1 && u.bbox.x1 > band.x0 && u.bbox.y0 < band.y1 - 1.0 && u.bbox.y1 > band.y0 + 1.0)
    };
    // Panels side by side, closer than a column gutter, with no text between.
    let beside = |a: &RectF, b: &RectF| {
        let v_overlap = a.y1.min(b.y1) - a.y0.max(b.y0);
        let (left, right) = if a.x0 <= b.x0 { (a, b) } else { (b, a) };
        let gap = right.x0 - left.x1;
        let band = RectF { x0: left.x1, y0: a.y0.max(b.y0), x1: right.x0, y1: a.y1.min(b.y1) };
        v_overlap > 0.6 * a.height().min(b.height())
            && gap < body * 0.8
            && !out.iter().any(|u| u.bbox.x0 < band.x1 - 1.0 && u.bbox.x1 > band.x0 + 1.0 && u.bbox.y0 < band.y1 && u.bbox.y1 > band.y0)
    };
    let mut merged: Vec<RectF> = Vec::with_capacity(figs.len());
    for f in figs {
        merged.push(f);
        loop {
            let last = *merged.last().unwrap();
            let Some(j) = (0..merged.len() - 1).find(|&j| overlap_frac(&last, &merged[j]) > 0.5 || overlap_frac(&merged[j], &last) > 0.5 || stacked(&last, &merged[j]) || beside(&last, &merged[j])) else { break };
            let o = merged.remove(j);
            *merged.last_mut().unwrap() = last.union(&o);
        }
    }
    out.extend(merged.into_iter().map(|bbox| Unit { kind: UnitKind::Figure, bbox, lines: Vec::new(), class: None, group: None, refs: refs::Ref::No }));
    // Lists are cut into entries last: the entries are small units, which the figure
    // labels above would take for labels of a drawing nearby.
    if !vertical {
        let debug = |name: &str| std::env::var(name).ok().and_then(|v| v.parse::<u32>().ok()) == Some(p.page + 1);
        out = toc::lists(out, debug("STRATA_DEBUG_TOC"));
        out = entries::split_hanging(out, p.scan, &p.rich.fonts, debug("STRATA_DEBUG_ENTRIES"));
    }
    (out, manuscript)
}

/// Running text: at least one in eight words is a function word (English and a
/// few European languages), as figure labels and table cells are not; CJK
/// text with sentence punctuation.
fn prose_like(t: &str) -> bool {
    const FUNCTION: [&str; 40] = [
        "the", "of", "and", "in", "to", "a", "is", "are", "was", "were", "for", "on", "with", "by", "as", "at", "from", "that", "this", "be", "or", "an", "which", "we", "it", "its", "not", "has", "have", "der", "die", "und", "das", "le", "la", "les", "et", "des", "el", "los",
    ];
    let words: Vec<String> = t.split_whitespace().map(|w| w.trim_matches(|c: char| !c.is_alphabetic()).to_lowercase()).filter(|w| !w.is_empty()).collect();
    if t.chars().filter(|&c| is_cjk(c)).count() >= 10 {
        return t.contains(['。', '、', '，', '．']);
    }
    words.len() >= 4 && words.iter().filter(|w| FUNCTION.contains(&w.as_str())).count() * 8 >= words.len()
}

fn caption_kind(t: &str) -> Option<bool> {
    // Some(true) for tables, Some(false) for figures.
    let t = t.trim_start();
    // "Figure 4 shows…", "Table 2 summarizes…": running text, not a caption (the
    // word after the number is a lowercase verb, not a title or a panel letter).
    let verb_after_number = || {
        let mut it = t.split_whitespace();
        it.next();
        let mut w = it.next().unwrap_or("");
        if w.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            // "Figure 2." / "Fig. 3:" end the label: a caption, whatever follows.
            if w.ends_with(['.', ':', '|']) {
                return false;
            }
            w = it.next().unwrap_or("");
        }
        w.chars().next().is_some_and(char::is_lowercase) && w.chars().filter(|c| c.is_alphabetic()).count() >= 3
    };
    // "Fig.8(a)に求められた…": a Japanese sentence (a particle follows the number).
    let particle_after_number = || {
        let rest = t.trim_start_matches(|c: char| c.is_ascii_alphabetic() || c == '.' || c == ' ' || c == '図' || c == '表');
        let rest = rest.trim_start_matches(|c: char| c.is_ascii_digit() || ('０'..='９').contains(&c) || matches!(c, '(' | ')' | '（' | '）' | '.' | '-' | '–' | ',' | ' ') || c.is_ascii_lowercase());
        rest.chars().next().is_some_and(|c| ('\u{3040}'..='\u{309F}').contains(&c))
    };
    if (!t.starts_with(['表', '図']) && verb_after_number()) || particle_after_number() {
        return None;
    }
    let starts = |p: &str| t.get(..p.len()).is_some_and(|h| h.eq_ignore_ascii_case(p)) && t.len() > p.len();
    let num_after = |p: &str| t.get(p.len()..).unwrap_or("").trim_start().chars().next().is_some_and(|c| c.is_ascii_digit() || matches!(c, 'I' | 'V' | 'X' | 'S'));
    // "表1", "図 2.3", "図一", "第3表": the label and its number. (A column of running
    // text can start with 表 or 図 too: "…地" + "表風化でできた…".)
    let numeral = |c: char| c.is_ascii_digit() || ('０'..='９').contains(&c) || "一二三四五六七八九十〇ⅠⅡⅢⅣⅤⅥⅦⅧⅨⅩ".contains(c);
    let cjk_label = |k: char| {
        t.strip_prefix(k).is_some_and(|r| r.trim_start().chars().next().is_some_and(numeral))
            || t.strip_prefix('第').is_some_and(|r| r.trim_start_matches(numeral).starts_with(k) && r.starts_with(numeral))
    };
    if (starts("table") && num_after("table")) || cjk_label('表') {
        Some(true)
    } else if (starts("fig.") && num_after("fig.")) || (starts("figure") && num_after("figure")) || cjk_label('図') || (starts("plate") && num_after("plate")) {
        Some(false)
    } else {
        None
    }
}

/// Whether the text right after a table caption is more of the caption (not the
/// table's): the sentence after a bare "Table 1" label; a paragraph set smaller than
/// the body between such a label and the table; the rest of a caption broken off
/// mid-sentence. The last two only in the caption's column, or level with the caption
/// in the next one (`in_column`: a caption set across two columns); text further off
/// in the other column is running text.
fn rest_of_caption(caption: &str, next: &str, next_lines: usize, smaller_than_body: bool, table_follows: bool, in_column: bool) -> bool {
    let bare = caption.split_whitespace().count() <= 3;
    (bare && next_lines <= 3 && (next.split_whitespace().count() >= 3 || next.trim_end().ends_with('.')))
        || (in_column && bare && smaller_than_body && table_follows && prose_like(next))
        || (in_column && smaller_than_body && !caption.trim_end().ends_with(['.', ':', '。']) && next.trim_start().starts_with(char::is_lowercase) && prose_like(next))
}

fn numbered_heading_depth(t: &str) -> Option<u8> {
    let t = t.trim_start();
    let mut depth = 0u8;
    let mut chars = t.chars().peekable();
    let mut saw_digit = false;
    let mut first_digits = 0;
    let mut ended_dot = false;
    loop {
        let mut any = 0;
        while let Some(c) = chars.peek() {
            if c.is_ascii_digit() {
                chars.next();
                any += 1;
            } else {
                break;
            }
        }
        if any == 0 {
            break;
        }
        // (A year after the number is the title's: "3.1986年噴火の開始まで", as OCR
        // reads "3. 1986年…" without its space.)
        if depth >= 1 && ended_dot && any >= 3 && first_digits <= 2 {
            let year: String = t.chars().take(t.chars().count() - chars.clone().count()).collect();
            let rest_start: String = year.chars().rev().take(any).collect::<Vec<_>>().into_iter().rev().collect();
            let after = &t[year.len()..];
            return after.chars().next().is_some_and(is_cjk).then_some(depth).filter(|_| rest_start.len() == 4);
        }
        if depth == 0 {
            first_digits = any;
        }
        saw_digit = true;
        depth += 1;
        ended_dot = false;
        match chars.peek() {
            Some('.') => {
                chars.next();
                ended_dot = true;
            }
            _ => break,
        }
    }
    let rest: String = chars.collect();
    // "2.1 | Methods" (Wiley) as well as "2.1 Methods".
    let title = rest.trim_start();
    let title = title.strip_prefix('|').map(str::trim_start).unwrap_or(title);
    // Japanese titles follow the number without a space ("1.はじめに", "2.1 伊豆大島"
    // as OCR reads "１．はじめに"); not a year or a quantity ("1986年", "3.5倍").
    let quantity = rest.starts_with(['万', '億', '千', '百', '倍', '年', '月', '日', '時', '分', '秒', '度', '個', '回', '割', '名', '人', '本', '枚', '点', '号', '巻', '頁', '％', '℃']);
    // (Also a symbol in Latin capitals that opens a Japanese title: "2.1A火口噴出物".)
    let opens_japanese = rest.chars().next().is_some_and(is_cjk) || (rest.starts_with(|c: char| c.is_ascii_uppercase()) && rest.chars().take(4).any(is_cjk));
    let cjk_title = (ended_dot || (depth >= 2 && !quantity)) && first_digits <= 2 && opens_japanese;
    // ("2. 1986 年噴火による…": a year opening a Japanese title.)
    let year_title = {
        let y: String = title.chars().take_while(|c| c.is_ascii_digit()).collect();
        y.len() == 4 && title[4..].trim_start().chars().next().is_some_and(is_cjk)
    };
    (saw_digit && ((rest.starts_with(char::is_whitespace) && (title.chars().next().is_some_and(|c| c.is_alphabetic()) || (year_title && first_digits <= 2))) || cjk_title)).then_some(depth)
}

/// The first character of the title after a section number: the next word after a
/// space ("3.1.3 NW Palawan…"), or what follows the number without one in a Japanese
/// title ("2.1伊豆大島の地質", "2.1A火口噴出物"); none for a quantity ("2.1以上の…").
fn numbered_title_opening(t: &str) -> Option<char> {
    let t = t.trim_start();
    let first = t.split_whitespace().next()?;
    let glued = first.trim_start_matches(|c: char| c.is_ascii_digit() || c == '.');
    if glued.len() < first.len() && !glued.is_empty() && (glued.starts_with(is_cjk) || (glued.starts_with(|c: char| c.is_ascii_uppercase()) && glued.chars().take(4).any(is_cjk))) {
        const NOT_TITLES: [&str; 11] = ["以上", "以下", "以内", "以降", "以前", "未満", "程度", "前後", "付近", "倍", "万"];
        return glued.chars().next().filter(|_| !NOT_TITLES.iter().any(|w| glued.starts_with(w)));
    }
    t.split_whitespace().nth(1).and_then(|w| w.chars().next())
}

/// A Japanese title, perhaps opening with a symbol in Latin capitals ("A火口とその噴出物").
fn japanese_title(t: &str) -> bool {
    // (Or with a year: "1986年11月噴火以後の状況".)
    let year = t.chars().take_while(|c| c.is_ascii_digit()).count() == 4 && t[4..].trim_start().starts_with('年');
    t.chars().next().is_some_and(is_cjk) || (t.starts_with(|c: char| c.is_ascii_uppercase()) && t.chars().take(4).any(is_cjk)) || year
}

/// Section numbering at the start of a heading, with its depth: "2.1 Methods",
/// "IV. Discussion", "1) Setting", "５．結論", "I. はじめに".
fn heading_number(t: &str) -> Option<u8> {
    if let Some(d) = numbered_heading_depth(t) {
        return Some(d);
    }
    let t = t.trim_start();
    let head: String = t.chars().take_while(|c| !c.is_whitespace()).collect();
    let rest = t[head.len()..].trim_start();
    let title_follows = |s: &str| s.chars().next().is_some_and(|c| c.is_alphabetic());
    // "I.はじめに", "IV．考察": Roman numerals right before a Japanese title.
    {
        let r: String = t.chars().take_while(|c| matches!(c, 'I' | 'V' | 'X')).collect();
        let after = &t[r.len()..];
        if !r.is_empty()
            && let Some(rest) = after.strip_prefix(['.', '．'])
            && rest.trim_start().chars().next().is_some_and(is_cjk)
        {
            return Some(1);
        }
    }
    // Roman numerals: "IV." (not "I" as a word).
    if let Some(r) = head.strip_suffix('.')
        && !r.is_empty()
        && r.chars().all(|c| matches!(c, 'I' | 'V' | 'X'))
        && title_follows(rest)
    {
        return Some(1);
    }
    // "1)" or full-width "１．" / "1．" followed by a title, with or without a space.
    let digits: String = t.chars().take_while(|c| c.is_ascii_digit() || ('０'..='９').contains(c)).collect();
    if !digits.is_empty() && digits.chars().count() <= 2 {
        let after = &t[digits.len()..];
        if let Some(r) = after.strip_prefix('．')
            && title_follows(r.trim_start())
        {
            return Some(1);
        }
        // (Not a note number in running text: "19)である。")
        // (A title may open with a year: "1)1986年11～12月の山頂噴火".)
        let year_title = |s: &str| s.chars().take_while(|c| c.is_ascii_digit()).count() == 4 && s.chars().nth(4).is_some_and(is_cjk);
        if let Some(r) = after.strip_prefix(')').or_else(|| after.strip_prefix('）'))
            && (title_follows(r.trim_start()) || year_title(r.trim_start()))
            && !(digits.chars().count() == 2 && r.trim_start().starts_with(|c: char| ('\u{3041}'..='\u{3096}').contains(&c)))
        {
            return Some(2);
        }
    }
    // "2-1地形", "2-1. 琉球列島に…", "3・2 試料…": subsections of Japanese papers.
    if let Some(d) = japanese_section_number(t) {
        return Some(d);
    }
    // "a.海嶺中軸部の…", "b) 緑海…": lettered subsections of Japanese papers.
    let mut it = t.chars();
    if let (Some(a), Some(b)) = (it.next(), it.next())
        && a.is_ascii_lowercase()
        && matches!(b, '.' | ')' | '．' | '）')
        && it.as_str().trim_start().chars().next().is_some_and(is_cjk)
    {
        return Some(2);
    }
    // "(1) A火口とその噴出物", "（2）": a subsection of Japanese papers.
    if let Some(r) = t.strip_prefix('(').or_else(|| t.strip_prefix('（')) {
        let digits: String = r.chars().take_while(|c| c.is_ascii_digit() || ('０'..='９').contains(c)).collect();
        let after = &r[digits.len()..];
        if !digits.is_empty()
            && digits.chars().count() <= 2
            && let Some(title) = after.strip_prefix(')').or_else(|| after.strip_prefix('）'))
            && japanese_title(title.trim_start())
        {
            return Some(2);
        }
    }
    None
}

/// The depth of a subsection number of a Japanese paper, the levels apart by a hyphen
/// or a middle dot ("2-1地形", "2-1. 琉球列島に…", "3・2 試料の採取", "2-1-3 …") or by
/// a stop and a space ("3. 2　観測の方法"), before a Japanese title; not a quantity
/// ("3-4日後", "1・2年").
fn japanese_section_number(t: &str) -> Option<u8> {
    let t = t.trim_start();
    let a = t.chars().take_while(|c| c.is_ascii_digit()).count();
    if !(1..=2).contains(&a) {
        return None;
    }
    let mut r = &t[a..];
    let mut depth = 1u8;
    let mut hyphens = true;
    while depth < 3 {
        let Some(next) = r.strip_prefix(['-', '－', '・', '･']).or_else(|| if depth == 1 { r.strip_prefix(". ") } else { None }) else { break };
        let b = next.chars().take_while(|c| c.is_ascii_digit()).count();
        if !(1..=2).contains(&b) {
            break;
        }
        hyphens &= r.starts_with(['-', '－']);
        depth += 1;
        r = &next[b..];
    }
    let rest = r.trim_start_matches(['.', '．']).trim_start();
    let quantity = rest.starts_with(['万', '億', '千', '百', '倍', '年', '月', '日', '時', '分', '秒', '度', '個', '回', '割', '名', '人', '本', '枚', '点', '号', '巻', '頁', '％', '℃', '週', 'カ', 'ヶ']);
    // (After a middle dot or a spaced stop, not a word in hiragana: "3. 2つの試料".)
    let kana = rest.starts_with(|c: char| ('\u{3041}'..='\u{3096}').contains(&c));
    (depth >= 2 && !quantity && japanese_title(rest) && (hyphens || !kana)).then_some(depth)
}

/// Japanese text that ends a sentence with a full stop ("…と考えられる．"): no
/// heading, unless numbered.
fn japanese_sentence_end(t: &str) -> bool {
    let t = t.trim();
    t.ends_with(['。', '．']) && t.chars().filter(|&c| is_cjk(c)).count() >= 4 && heading_number(t).is_none()
}

/// Text set letter by letter: four or more tokens, nearly all single letters.
fn letter_spaced(t: &str) -> bool {
    let tokens: Vec<&str> = t.split_whitespace().collect();
    tokens.len() >= 4 && tokens.iter().filter(|w| w.chars().count() == 1).count() * 10 >= tokens.len() * 8
}

/// Front-matter headings that are headings even before the body starts.
/// A heading of the closing matter: acknowledgements, appendices, conclusions.
fn is_closing_heading(t: &str) -> bool {
    let l: String = t.trim().trim_end_matches([':', '.']).to_lowercase().chars().filter(|c| !c.is_whitespace()).collect();
    ["acknowledgements", "acknowledgments", "acknowledgement", "acknowledgment", "appendix", "conclusions", "conclusion", "謝辞", "付録", "おわりに", "まとめ", "結論", "結語", "あとがき"].contains(&l.as_str())
}

fn is_front_heading(t: &str) -> bool {
    // Compared without spaces: tracked capitals come with stray ones ("SU MMARY").
    let l: String = t.trim().trim_end_matches([':', '.']).to_lowercase().chars().filter(|c| !c.is_whitespace()).collect();
    ["abstract", "summary", "keypoints", "keywords", "highlights", "plainlanguagesummary", "introduction", "articleinfo", "要旨", "概要", "要約", "はじめに", "序論", "緒言"].contains(&l.as_str())
}

/// An author line: personal names ("A. B. Surname", "Firstname Surname",
/// "SURNAME") separated by commas, "and", "&", "·" or affiliation marks. Each
/// name is a short group of name-like words; a Title Case title has long groups
/// and function words. Only meaningful in the front matter.
fn is_byline(t: &str) -> bool {
    if t.chars().count() > 600 || is_front_heading(t) {
        return false;
    }
    // A short CJK name ("勝間田明男").
    let compact: String = t.chars().filter(|c| !c.is_whitespace() && !matches!(c, '*' | '＊')).collect();
    if (2..=6).contains(&compact.chars().count()) && compact.chars().all(is_cjk) {
        return true;
    }
    // CJK names apart by affiliation marks or "・" ("曽屋龍典*1 阪口圭一*3",
    // "遠藤邦彦・千葉達朗"); a name's own spaces ("中野 俊") do not part it.
    if t.chars().filter(|&c| is_cjk(c)).count() >= 4 {
        let names: Vec<String> = t
            .split(|c: char| matches!(c, '*' | '＊' | '・' | '，' | ',' | '、' | '†' | '‡' | '}' | ')' | '(' | '）' | '（') || c.is_ascii_digit() || ('０'..='９').contains(&c) || ('¹'..='⁹').contains(&c))
            .map(|g| g.chars().filter(|c| !c.is_whitespace()).collect::<String>())
            .filter(|g| !g.is_empty())
            .collect();
        // (Names written apart by wide spaces only: "中野 俊  星住英夫".)
        let names: Vec<String> = if names.len() == 1 {
            t.replace('　', "  ").split("  ").map(|g| g.chars().filter(|c| !c.is_whitespace()).collect::<String>()).filter(|g| !g.is_empty()).collect()
        } else {
            names
        };
        let name = |g: &String| (2..=7).contains(&g.chars().count()) && g.chars().all(is_cjk);
        if names.len() >= 2 && names.iter().filter(|g| name(g)).count() * 10 >= names.len() * 9 {
            return true;
        }
    }
    let cleaned: String = t
        .chars()
        .map(|c| if matches!(c, ',' | ';' | '·' | '•' | '&' | '*' | '＊' | '∗' | '⁎' | '†' | '‡' | '§' | '¶' | '#' | '(' | ')') || c.is_ascii_digit() { '|' } else { c })
        .collect();
    let cleaned = cleaned.replace(" and ", "|").replace(" und ", "|").replace(" et ", "|");
    let groups: Vec<Vec<&str>> = cleaned
        .split('|')
        .map(|g| g.split_whitespace().filter(|w| !matches!(*w, "and" | "und" | "et") && w.chars().any(char::is_alphabetic)).collect::<Vec<_>>())
        .filter(|g| !g.is_empty())
        .collect();
    if groups.is_empty() {
        return false;
    }
    const PARTICLES: [&str; 18] = ["de", "da", "di", "del", "della", "van", "von", "der", "den", "la", "le", "du", "dos", "das", "y", "e", "bin", "ter"];
    let name_like = |w: &str| {
        let w = w.trim_matches(|c: char| !c.is_alphanumeric() && c != '.');
        let letters: Vec<char> = w.chars().filter(|c| c.is_alphabetic()).collect();
        if letters.is_empty() || letters.len() > 16 {
            return false;
        }
        // Initials: "A.", "A.B.", "J.-C."
        let initials = w.contains('.') && letters.len() <= 3 && letters.iter().all(|c| c.is_uppercase());
        // "Smith", "SMITH", "McCloskey", "LaFemina", "D’Antonio".
        let capitalised = letters[0].is_uppercase() && (letters[1..].iter().any(|c| c.is_lowercase()) || letters.iter().all(|c| c.is_uppercase()));
        // A lone lowercase letter is an affiliation mark ("Smith a").
        initials || capitalised || PARTICLES.contains(&w) || (letters.len() == 1 && letters[0].is_lowercase())
    };
    // Each group a name of one to six words ("Jr." alone is a group too).
    let good = groups.iter().filter(|g| g.len() <= 6 && g.iter().all(|w| name_like(w))).count();
    let words: usize = groups.iter().map(|g| g.len()).sum();
    // A single name has two to four words.
    if groups.len() == 1 {
        return good == 1 && (2..=4).contains(&words);
    }
    good * 10 >= groups.len() * 9
}

/// A heading set in capitals ("VOLCANIC FLOW TYPES AND DISTRIBUTION"), as older
/// papers do: short, nearly all letters uppercase, no closing punctuation.
fn caps_heading(t: &str) -> bool {
    let t = t.trim();
    let letters: Vec<char> = t.chars().filter(|c| c.is_alphabetic()).collect();
    letters.len() >= 6
        && t.chars().count() <= 100
        && letters.iter().filter(|c| c.is_uppercase()).count() * 10 >= letters.len() * 9
        && !t.ends_with([',', ';', '.'])
        && t.chars().filter(char::is_ascii_digit).count() <= 4
}

/// An author line with the marks of one: commas or "and" between names,
/// initials, affiliation numbers or asterisks.
fn is_strong_byline(t: &str) -> bool {
    let initials = t.split_whitespace().any(|w| {
        let l: Vec<char> = w.chars().filter(|c| c.is_alphabetic()).collect();
        w.contains('.') && !l.is_empty() && l.len() <= 3 && l.iter().all(|c| c.is_uppercase())
    });
    let separators = t.chars().filter(|c| matches!(c, ',' | '·' | ';')).count();
    is_byline(t) && (initials || separators >= 2 || t.contains(['*', '＊', '∗', '†', '‡']) || t.chars().any(|c| c.is_ascii_digit()))
}

/// The opening of a note (affiliation, correspondence, dates, editor, copyright,
/// supplementary material), as opposed to running text.
fn note_opening(t: &str) -> bool {
    let t = t.trim_start();
    let l = t.to_lowercase();
    const STARTS: [&str; 23] = [
        "corresponding author",
        "*corresponding",
        "* corresponding",
        "e-mail",
        "email:",
        "email address",
        "received",
        "accepted",
        "editorial handling",
        "editorial responsibility",
        "handling editor",
        "responsible editor",
        "communicated by",
        "citation:",
        "present address",
        "current address",
        "tel.",
        "tel:",
        "fax:",
        "electronic supplementary material",
        "supplementary information",
        "additional supporting information",
        "orcid",
    ];
    // (Not "§", which numbers sections as often as notes.)
    STARTS.iter().any(|s| l.starts_with(s)) || t.starts_with(['*', '†', '‡', '©', '∗'])
}

/// Text that repeats itself: few distinct words among many, or a short run of a
/// couple of distinct characters ("縫縫").
fn repetitive(t: &str) -> bool {
    let words: Vec<&str> = t.split_whitespace().collect();
    if words.len() >= 6 {
        let distinct: std::collections::HashSet<&str> = words.iter().copied().collect();
        return distinct.len() * 10 < words.len() * 6;
    }
    let c: Vec<char> = t.chars().filter(|c| !c.is_whitespace()).collect();
    let distinct: std::collections::HashSet<char> = c.iter().copied().collect();
    (2..=6).contains(&c.len()) && distinct.len() * 2 <= c.len()
}

/// Only the labels of a figure's panels: "(a) (b) (c)", "(2)", "A'", "a b".
fn panel_labels(t: &str) -> bool {
    let words: Vec<&str> = t.split_whitespace().collect();
    !words.is_empty()
        && words.iter().all(|w| {
            let core: String = w.chars().filter(|c| !matches!(c, '(' | ')' | '（' | '）' | '\'' | '’' | '.' | ',')).collect();
            (1..=2).contains(&core.chars().count()) && core.chars().all(|c| c.is_ascii_alphanumeric())
        })
}

/// The dates of a paper's receipt and acceptance ("(1988年1月5日受付,1988年3月18日受理)",
/// "(Received July 13, 1992; Revised …)").
fn dates_line(t: &str) -> bool {
    let l = t.trim().trim_start_matches(['(', '（']).to_lowercase();
    t.chars().count() <= 120 && t.chars().any(|c| c.is_ascii_digit()) && (t.contains("受付") || t.contains("受理") || l.starts_with("received") || l.starts_with("manuscript received"))
}

/// "References", "Literature Cited", "参考文献"...
fn is_references_heading(t: &str) -> bool {
    let l = t.trim().trim_end_matches([':', '.']).to_lowercase();
    let l = l.trim_start_matches(|c: char| c.is_ascii_digit() || c == '.' || c == ' ');
    ["references", "reference", "bibliography", "literature cited", "references cited", "cited literature", "works cited", "参考文献", "引用文献", "文献", "references and notes", "methods references"].contains(&l)
}

/// Publisher boilerplate that is not part of the text: copyright and licence
/// lines, banners, download stamps. Shown as notes and kept out of paragraphs.
fn is_boilerplate(t: &str) -> bool {
    let l = t.trim().to_lowercase();
    if l.chars().count() > 500 {
        return false;
    }
    const STARTS: [&str; 14] = [
        "copyright",
        "©",
        "paper number",
        "printed in",
        "contents lists available at",
        "journal homepage",
        "this article is protected by copyright",
        "this article has been accepted for publication",
        "downloaded from",
        "this is an open access article",
        "open access this article",
        "published by elsevier",
        "all rights reserved",
        "crown copyright",
    ];
    STARTS.iter().any(|s| l.starts_with(s)) || l.contains("all rights reserved") || (l.contains("creative commons") && l.contains("licen") && l.chars().count() < 400)
}

/// The number that a numbered item of a list opens with ("3. Internal velocity in the
/// beds", "4) …"): digits, a stop or a bracket, and words.
fn item_number(t: &str) -> Option<u32> {
    let t = t.trim_start();
    // (Numbered references, "1. R. S. J. Sparks, J. Volcanol. …", are entries of a list of
    // their own kind.)
    if !t.starts_with(|c: char| c.is_ascii_digit()) || t.chars().filter(|c| c.is_alphabetic()).count() < 3 {
        return None;
    }
    // (A weak sign of a reference, a capitalised word near a year, means nothing in a
    // sentence of prose: "1. Distribution of 1986 craters, cinder cones and lava flows were…".)
    let prose = t.split_whitespace().take(20).filter(|w| w.chars().count() >= 2 && w.trim_end_matches([',', '.', ';']).chars().all(|c| c.is_ascii_lowercase())).count() >= 6;
    match refs::lead(t) {
        refs::Lead::No => {}
        refs::Lead::Weak if prose => {}
        _ => return None,
    }
    refs::marker(t)
}

/// A unit that is an item of a numbered list: the text unit before it in the reading order
/// carries the number that comes before its own, or the one after it the number after.
fn numbered_item(units: &[Unit], i: usize) -> bool {
    let Some(n) = item_number(&units[i].text()) else { return false };
    let number_of = |k: usize| (units[k].kind == UnitKind::Text).then(|| item_number(&units[k].text())).flatten();
    let before = (0..i).rev().find(|&k| units[k].kind == UnitKind::Text).and_then(number_of);
    let after = (i + 1..units.len()).find(|&k| units[k].kind == UnitKind::Text).and_then(number_of);
    (n >= 2 && before == Some(n - 1)) || after == Some(n + 1)
}

fn is_list_marker(t: &str) -> bool {
    let t = t.trim_start();
    t.starts_with(['•', '·', '▪', '●', '◦', '‣', '–', '・']) || {
        let mut it = t.chars();
        let a = it.next();
        let b = it.next();
        matches!((a, b), (Some('('), Some(c)) if c.is_ascii_alphanumeric()) && t.find(')').is_some_and(|i| i <= 4)
    }
}

/// An item opening with a list marker ([`is_list_marker`]) that holds text after the
/// marker, a word first: not a bullet or a number in brackets ("(466)") alone, nor a
/// subtitle set between dashes ("– A subtitle –"), nor an equation whose number the
/// reading order put in front ("(4) D = C/C") or that a dash opens ("– (x, y) …").
fn item_has_text(t: &str) -> bool {
    let t = t.trim();
    let rest = match t.chars().next() {
        Some('(') => t.find(')').map_or("", |k| &t[k + 1..]),
        Some(m) if t.ends_with(m) => "",
        Some(m) => &t[m.len_utf8()..],
        None => "",
    };
    let rest = rest.trim_start();
    rest.chars().next().is_some_and(char::is_alphabetic) && rest.chars().filter(|c| c.is_alphabetic()).count() >= 2 && !rest.contains(['=', '＝'])
}

/// The last token of `prev` is a URL or DOI cut at a line end, and `next`
/// carries on with it: no space between them.
fn url_continues(prev: &str, next: &str) -> bool {
    let Some(tok) = prev.split_whitespace().last() else { return false };
    let url = tok.contains("://") || tok.starts_with("www.") || tok.starts_with("doi:") || tok.starts_with("doi.org") || (tok.starts_with("10.") && tok.contains('/'));
    let open_end = tok.ends_with(['/', '.', '_', '-', '=', '?', '&', '#']);
    let first = next.trim_start().chars().next();
    url && open_end && first.is_some_and(|c| !c.is_uppercase() && !c.is_whitespace())
}

/// Join text that ends in a hyphen to the text that follows it (the next line,
/// or the next part of a paragraph): without a space, dropping the hyphen of a
/// word broken in two and keeping that of a compound. Returns false, and does
/// nothing, when `prev` does not end in a hyphen after a letter or digit.
fn join_hyphenated(prev: &mut Vec<Span>, next: &str, lex: &hyphen::Lexicon) -> bool {
    while prev.len() > 1 && prev.last().is_some_and(|s| s.text.trim().is_empty()) {
        prev.pop();
    }
    let Some(s) = prev.last_mut() else { return false };
    let t = s.text.trim_end();
    let Some(h) = t.chars().last().filter(|&c| hyphen::is_hyphen(c) || c == '–') else { return false };
    let before = t[..t.len() - h.len_utf8()].chars().last();
    if !before.is_some_and(char::is_alphanumeric) || next.trim_start().is_empty() {
        return false;
    }
    let keep = match (hyphen::word_before_hyphen(t), hyphen::word_after(next)) {
        // An en dash between words or numbers ("lithosphere–asthenosphere") stays.
        _ if h == '–' => true,
        // A soft hyphen is a word broken by the typesetter; between numbers, where
        // nothing is hyphenated, a range a font encodes as U+00AD ("112­" / "118").
        _ if h == '\u{00AD}' => before.is_some_and(|c| c.is_ascii_digit()) && next.trim_start().starts_with(|c: char| c.is_ascii_digit()),
        // "GE-" / "OFON": the joined word is in the document.
        (Some(a), None) if hyphen::word_after_any(next).is_some_and(|b| lex.has_word(&format!("{a}{b}"))) => false,
        (Some(a), Some(b)) => lex.keep_hyphen(a, b),
        // Before a capital or a digit ("Plio-" / "Pleistocene", "1980-" / "1990"),
        // or after a digit ("SO2-" / "rich"): a compound.
        _ => true,
    };
    let len = t.len();
    s.text.truncate(len);
    if !keep {
        s.text.truncate(len - h.len_utf8());
    } else if h == '\u{00AD}' {
        // (Soft hyphens left in the text are dropped later.)
        s.text.truncate(len - h.len_utf8());
        s.text.push('-');
    }
    true
}

/// Split a unit's characters into styled spans.
/// Superscripts that OCR reads on the line (it gives every character one size):
/// the exponent of a power of ten after a number ("7.9×107 tons", "6 x 104") and
/// the power of a unit of length after a quantity ("0.053km3", "1000万m3").
fn ocr_superscripts(s: Span) -> Vec<Span> {
    if s.style.sup || s.style.sub || s.style.mono {
        return vec![s];
    }
    let c: Vec<char> = s.text.chars().collect();
    // Character ranges to raise.
    let mut raise: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i < c.len() {
        // "×10" / "x10" / "x 10" after a digit, then one or two digits.
        if matches!(c[i], '×' | 'x' | 'X') {
            let mut k = i;
            let before = (0..i).rev().find(|&j| c[j] != ' ').map(|j| c[j]);
            k += 1;
            while k < c.len() && c[k] == ' ' {
                k += 1;
            }
            if before.is_some_and(|b| b.is_ascii_digit()) && c.get(k) == Some(&'1') && c.get(k + 1) == Some(&'0') {
                let e0 = k + 2;
                let mut e1 = e0;
                if c.get(e1) == Some(&'-') || c.get(e1) == Some(&'−') {
                    e1 += 1;
                }
                let d0 = e1;
                while e1 < c.len() && c[e1].is_ascii_digit() {
                    e1 += 1;
                }
                let digits = e1 - d0;
                if (1..=2).contains(&digits) && c[d0] != '0' && !c.get(e1).is_some_and(|n| n.is_ascii_digit() || *n == '.') {
                    raise.push((e0, e1));
                    i = e1;
                    continue;
                }
            }
        }
        // "km3", "m2", "cm3" after a quantity, not running into a word.
        if matches!(c[i], '2' | '3') && i >= 1 && c[i - 1] == 'm' {
            let unit_start = if i >= 2 && matches!(c[i - 2], 'k' | 'c' | 'm') { i - 2 } else { i - 1 };
            let before = (0..unit_start).rev().find(|&j| c[j] != ' ').map(|j| c[j]);
            let quantity = before.is_some_and(|b| b.is_ascii_digit() || matches!(b, '万' | '億' | '千'));
            let attached = unit_start == 0 || !c[unit_start - 1].is_ascii_alphabetic();
            if quantity && attached && !c.get(i + 1).is_some_and(|n| n.is_ascii_alphanumeric()) {
                raise.push((i, i + 1));
            }
        }
        i += 1;
    }
    if raise.is_empty() {
        return vec![s];
    }
    let mut out = Vec::new();
    let mut at = 0;
    for (a, b) in raise {
        if a > at {
            out.push(Span { text: c[at..a].iter().collect(), style: s.style, link: s.link.clone() });
        }
        out.push(Span { text: c[a..b].iter().collect(), style: Style { sup: true, ..s.style }, link: s.link.clone() });
        at = b;
    }
    if at < c.len() {
        out.push(Span { text: c[at..].iter().collect(), style: s.style, link: s.link.clone() });
    }
    out
}

/// How superscripts and subscripts are told from the text beside them: by the
/// glyph origin against the line's baseline, or by the centre of the glyph box
/// against the centre of the line's box. `STRATA_SUPSUB=bbox|origin` chooses
/// (for comparisons); the default is [`SupSubRule::Origin`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SupSubRule {
    Bbox,
    Origin,
}

fn supsub_rule() -> SupSubRule {
    static RULE: std::sync::OnceLock<SupSubRule> = std::sync::OnceLock::new();
    *RULE.get_or_init(|| match std::env::var("STRATA_SUPSUB").as_deref() {
        Ok("bbox") => SupSubRule::Bbox,
        _ => SupSubRule::Origin,
    })
}

/// The baseline each glyph of a line is raised or lowered from, as a distance
/// along `n`, the unit vector across the line `dir` that points below it: the
/// line's baseline (the median origin of its letters and digits at its type size
/// `med`, neither smaller nor much larger), or, where the nearest such glyph
/// before it (or else after it) lies well off that, the origin of that glyph. That
/// glyph is the one a superscript or subscript belongs to, and the line's glyphs
/// need not share one baseline (the numerators and denominators of a formula set
/// as one line); a letter an equation editor set a little low (an "ε" before its
/// subscript) is on the line's baseline. Signs do not count: they can be raised at full size
/// (the minus of "10−3" taken from a symbol font). None where the line has no
/// letter or digit at its size.
fn glyph_baselines(chars: &[crate::rich::RichChar], dir: [f32; 2], med: f32) -> ([f32; 2], Vec<Option<f32>>) {
    let len = dir[0].hypot(dir[1]);
    let n = if len > 0.01 { [-dir[1] / len, dir[0] / len] } else { [0.0, 1.0] };
    let base = |c: &crate::rich::RichChar| (c.c.is_alphanumeric() && c.size >= med * 0.8 && c.size <= med * 1.25).then(|| c.origin[0] * n[0] + c.origin[1] * n[1]);
    let mut all: Vec<f32> = chars.iter().filter_map(base).collect();
    all.sort_by(f32::total_cmp);
    let Some(&line) = all.get(all.len() / 2) else { return (n, vec![None; chars.len()]) };
    let snap = |b: f32| if (b - line).abs() <= med * 0.1 { line } else { b };
    let mut at: Vec<Option<f32>> = Vec::with_capacity(chars.len());
    let mut last = None;
    for c in chars {
        at.push(last);
        last = base(c).map(snap).or(last);
    }
    let mut next = None;
    for (k, c) in chars.iter().enumerate().rev() {
        if at[k].is_none() {
            at[k] = next;
        }
        next = base(c).map(snap).or(next);
    }
    (n, at)
}

/// Raised (superscript) or lowered (subscript): how far the origin of a glyph set
/// smaller than its line lies off the baseline `base` along `n`
/// ([`glyph_baselines`]), in the line's type size `med`. A glyph on the baseline
/// is neither (small capitals, a smaller font in the line), unless it is a letter
/// or digit at little more than half the size: that reads as a subscript ("H2O"
/// set with a half-size "2" on the baseline). Dashes, bullets and private-use
/// glyphs are neither: a font set smaller and centred on the line for them is
/// not a script (an em dash from a CJK font, "•" between author names).
fn raised_or_lowered(c: &crate::rich::RichChar, n: [f32; 2], base: f32, med: f32) -> (bool, bool) {
    if matches!(c.c, '—' | '―' | '•' | '‣' | '⁃' | '◦' | '●' | '○' | '■' | '□' | '▪' | '▫' | '◆' | '◇' | '・' | '\u{E000}'..='\u{F8FF}') {
        return (false, false);
    }
    let off = c.origin[0] * n[0] + c.origin[1] * n[1] - base;
    let tiny = c.size <= med * SUB_SIZE && c.c.is_alphanumeric() && !is_cjk(c.c);
    (off < -med * SUP_RISE, off > med * SUB_DROP || (tiny && off >= -med * SUB_DROP))
}

/// Least rise of a superscript and drop of a subscript, in the line's type size.
/// (In the sample of 99 papers, glyphs on the baseline lie within 0.01 of it,
/// subscripts 0.08 to 0.75 below and superscripts 0.23 to 1.0 above.)
const SUP_RISE: f32 = 0.12;
const SUB_DROP: f32 = 0.05;
/// Largest size, in the line's, of a letter or digit on the baseline that is a
/// subscript. (Measured: such subscripts at 0.5 and 0.6; paragraph numbers
/// "[1]" at 0.63 and small capitals at 0.7 or more, which are not.)
const SUB_SIZE: f32 = 0.61;

fn spans_of(u: &Unit, fonts: &[FontInfo], links: &[(RectF, String)], vertical: bool, scan: bool, lex: &hyphen::Lexicon) -> Vec<Span> {
    let mut spans: Vec<Span> = Vec::new();
    let mut prev_last: Option<char> = None;
    for (li, l) in u.lines.iter().enumerate() {
        let med = line_size(l);
        let lcy = (l.bbox.y0 + l.bbox.y1) * 0.5;
        // (Vertical text and OCR, whose glyphs have no baseline of their own, go by the boxes.)
        let by_origin = !(vertical || scan || l.vertical || supsub_rule() == SupSubRule::Bbox);
        let first = l.chars.first().map(|c| c.c);
        if li > 0 && !vertical && join_hyphenated(&mut spans, &l.text(), lex) {
            // Joined at a hyphen, without a space.
        } else if li > 0 && !vertical && url_continues(&spans_text(&spans), &l.text()) {
            // A URL or DOI broken at a line end ("https://doi." / "org/10…").
            while let Some(s) = spans.last_mut()
                && s.text.ends_with(' ')
            {
                s.text.pop();
            }
        } else if li > 0 {
            let before = spans.last().and_then(|s| s.text.trim_end().chars().last());
            let join_tight = vertical
                || matches!((prev_last, first), (Some(a), Some(b)) if is_cjk(a) || is_cjk(b))
                // A dash, a slash, an opening bracket or a soft hyphen at the line end
                // continues without a space ("98–" / "85 Ma", "(U–Th)/" / "He").
                || matches!(before, Some('–' | '—' | '/' | '(' | '[' | '\u{AD}'))
                || first == Some(' ');
            if !join_tight
                && let Some(s) = spans.last_mut()
                && !s.text.ends_with(' ')
            {
                // Not inside a superscript ("Vaswani∗"): those are trimmed below.
                if s.style.sup || s.style.sub {
                    spans.push(Span { text: " ".into(), style: Style::default(), link: None });
                } else {
                    s.text.push(' ');
                }
            }
        }
        let cleaned = if vertical { l.chars.clone() } else { chars::clean_line(&l.chars, fonts, scan, is_math_font) };
        let cleaned = if scan { chars::drop_cjk_spaces(cleaned) } else { cleaned };
        let line_chars = attach_accents(&cleaned);
        let (n, bases) = if by_origin { glyph_baselines(&line_chars, l.dir, med) } else { ([0.0, 1.0], vec![None; line_chars.len()]) };
        for (c, base) in line_chars.iter().zip(bases) {
            let f = fonts.get(c.font as usize);
            // (On a scan the boxes of punctuation and brackets are small and low or high
            // whatever the type: only Latin and Greek letters and digits are raised or lowered.)
            let small = c.size < med * 0.8 && !vertical && !c.c.is_whitespace() && (!scan || (c.c.is_alphanumeric() && !is_cjk(c.c)));
            let cy = (c.bbox.y0 + c.bbox.y1) * 0.5;
            let (sup, sub) = match base {
                Some(b) => raised_or_lowered(c, n, b, med),
                None => (cy < lcy - med * 0.1, cy > lcy + med * 0.1),
            };
            // (The fonts of an OCR layer carry no weight or slant worth marking up.)
            let style = Style {
                bold: !scan && (c.bold || f.is_some_and(font_bold)),
                italic: !scan && f.is_some_and(font_italic),
                sup: small && sup,
                sub: small && sub,
                mono: f.is_some_and(|f| f.monospaced),
                math: false,
            };
            let (cx, ccy) = c.bbox.center();
            let link = links.iter().find(|(r, _)| r.contains(cx, ccy)).map(|(_, u)| u.clone());
            match spans.last_mut() {
                Some(s) if s.style == style && s.link == link => s.text.push(c.c),
                // A space after a superscript or subscript is a plain space (trimmed
                // off the superscript below it would be lost: "km3of").
                Some(s) if c.c == ' ' && s.link == link && !(s.style.sup || s.style.sub) => s.text.push(' '),
                _ => spans.push(Span { text: c.c.to_string(), style, link }),
            }
        }
        prev_last = l.chars.last().map(|c| c.c);
    }
    for s in &mut spans {
        if s.style.sup || s.style.sub {
            s.text = s.text.trim().to_string();
        }
    }
    if scan {
        spans = spans.into_iter().flat_map(ocr_superscripts).collect();
    }
    // A degree sign typeset as a raised ring (TeX "^\circ": 6◦–10◦) or as a raised "o"
    // after a digit (25oC) is the degree sign.
    for i in 0..spans.len() {
        if !spans[i].style.sup {
            continue;
        }
        let ring = matches!(spans[i].text.as_str(), "◦" | "∘" | "º");
        let letter = matches!(spans[i].text.as_str(), "o" | "O") && i > 0 && spans[i - 1].text.trim_end().ends_with(|c: char| c.is_ascii_digit());
        if ring || letter {
            spans[i].text = "°".into();
            spans[i].style.sup = false;
        }
    }
    // A spacing accent set in another font forms its own span; move it onto the
    // letter it belongs to before composing.
    let mut i = 0;
    while i + 1 < spans.len() {
        let t = spans[i].text.as_str();
        if t.chars().count() == 1 && matches!(t, "\u{00B4}" | "\u{00A8}" | "\u{02C6}" | "\u{02DC}" | "\u{02C7}" | "\u{00B8}" | "\u{02DA}") {
            let acc = spans.remove(i).text;
            spans[i].text.insert_str(0, &acc);
        } else {
            i += 1;
        }
    }
    for s in &mut spans {
        use unicode_normalization::UnicodeNormalization;
        // (Control characters, BEL in the headings of one publisher, are no text.)
        s.text = fix_accents(&s.text).nfc().filter(|c| !c.is_control() || *c == '\t').collect();
    }
    let mut merged: Vec<Span> = Vec::with_capacity(spans.len());
    for s in spans {
        match merged.last_mut() {
            Some(m) if m.style == s.style && m.link == s.link => m.text.push_str(&s.text),
            _ => merged.push(s),
        }
    }
    let mut spans = merged;
    // Soft hyphens (U+00AD) are the typesetter's hyphenation hints, not text: in the
    // reflowed text they doubled hyphens and split words. One space at a join.
    let mut after_space = false;
    let mut prev_last: Option<char> = None;
    for s in &mut spans {
        if s.text.contains('\u{AD}') {
            s.text = s.text.replace('\u{AD}', "");
        }
        // A ring after a digit at text size is a degree sign too ("25◦C").
        if s.text.contains('◦') {
            let mut out = String::with_capacity(s.text.len());
            let mut prev = prev_last;
            for c in s.text.chars() {
                out.push(if c == '◦' && prev.is_some_and(|p| p.is_ascii_digit()) { '°' } else { c });
                if c != ' ' {
                    prev = Some(c);
                }
            }
            s.text = out;
        }
        prev_last = s.text.chars().rev().find(|c| *c != ' ').or(prev_last);
        // Spaces inside a web address ("doi .org /10 .1016"): none belong there.
        if s.link.is_some() || s.text.contains("doi.org") || s.text.contains("http") || s.text.contains("www.") {
            s.text = unspace_address(&s.text);
        }
        while s.text.contains("  ") {
            s.text = s.text.replace("  ", " ");
        }
        if after_space && s.text.starts_with(' ') {
            s.text.remove(0);
        }
        after_space = s.text.ends_with(' ');
    }
    // A letter from another font inside an emphasised word ("Tkal" "č" "ić") takes
    // the word's emphasis; as its own span it broke the markers in two.
    for i in 1..spans.len().saturating_sub(1) {
        let (a, b, s) = (spans[i - 1].style, spans[i + 1].style, spans[i].style);
        if a == b
            && a != s
            && (Style { bold: a.bold, italic: a.italic, ..s } == a)
            && spans[i].text.chars().count() <= 2
            && spans[i].text.chars().all(char::is_alphabetic)
            && !spans[i - 1].text.ends_with(char::is_whitespace)
            && !spans[i + 1].text.starts_with(char::is_whitespace)
            && spans[i - 1].link == spans[i].link
            && spans[i + 1].link == spans[i].link
        {
            spans[i].style = a;
        }
    }
    let mut merged: Vec<Span> = Vec::with_capacity(spans.len());
    for s in spans {
        match merged.last_mut() {
            Some(m) if m.style == s.style && m.link == s.link => m.text.push_str(&s.text),
            _ => merged.push(s),
        }
    }
    let mut spans = merged;
    spans.retain(|s| !s.text.is_empty());
    spans
}

/// Letters set apart with spacing ("G E O P H YS I C S") joined into the word.
/// A run of at least four one- or two-letter capital tokens, most of them single.
fn collapse_letterspacing(s: &str) -> String {
    let tokens: Vec<&str> = s.split(' ').collect();
    let caps = |t: &str| (1..=2).contains(&t.chars().count()) && t.chars().all(|c| c.is_uppercase());
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let mut j = i;
        while j < tokens.len() && caps(tokens[j]) {
            j += 1;
        }
        let singles = tokens[i..j].iter().filter(|t| t.chars().count() == 1).count();
        if j - i >= 4 && singles * 3 >= (j - i) * 2 {
            out.push(tokens[i..j].concat());
            i = j;
        } else {
            out.push(tokens[i].to_string());
            i += 1;
        }
    }
    out.join(" ")
}

fn spans_text(spans: &[Span]) -> String {
    spans.iter().map(|s| s.text.as_str()).collect()
}

fn ends_sentence(t: &str) -> bool {
    let t = t.trim_end();
    (t.ends_with(['.', '!', '?', ':', '。', '．', '！', '？', '」', '』', '）', ')']) || t.is_empty()) && abbreviation_end(t) != Some(Abbrev::Word)
}

/// An abbreviation whose stop ends a text (see [`abbreviation_end`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Abbrev {
    /// "e.g.", "i.e.", "cf.": words follow; a sentence never ends with one.
    Word,
    /// "Fig.", "Eq.", "No.": a number follows (a word after it belongs elsewhere:
    /// "…(Fig." + "shows that" is text out of order).
    Number,
    /// "et al.", an initial ("J.", "T.K."): a sentence can end with one as well as
    /// go on with "(2017)" or a lowercase word.
    Name,
}

/// The stop at the end of the text closes an abbreviation, and which kind.
fn abbreviation_end(t: &str) -> Option<Abbrev> {
    let t = t.trim_end();
    if !t.ends_with('.') {
        return None;
    }
    // ("e. g." and "i. e." set with a space.)
    if t.ends_with(" e. g.") || t.ends_with(" i. e.") || t.ends_with("(e. g.") || t.ends_with("(i. e.") {
        return Some(Abbrev::Word);
    }
    let last = t.rsplit(char::is_whitespace).next().unwrap_or("").trim_start_matches(['(', '[', '“', '"', '‘', '\'']);
    const WORD: [&str; 11] = ["e.g.", "i.e.", "cf.", "Cf.", "viz.", "vs.", "ca.", "approx.", "Dr.", "Prof.", "Mt."];
    const NUMBER: [&str; 18] = ["Fig.", "Figs.", "fig.", "figs.", "Eq.", "Eqs.", "eq.", "eqs.", "Eqn.", "Eqns.", "Ref.", "Refs.", "Sect.", "Sec.", "Tab.", "Chap.", "No.", "Nos."];
    if last == "al." {
        return t.trim_end_matches("al.").trim_end().ends_with("et").then_some(Abbrev::Name);
    }
    if WORD.contains(&last) {
        return Some(Abbrev::Word);
    }
    if NUMBER.contains(&last) {
        return Some(Abbrev::Number);
    }
    // Initials: one to three capitals, each with its stop.
    let letters: Vec<char> = last.chars().filter(|c| *c != '.').collect();
    let initial = (1..=3).contains(&letters.len()) && letters.iter().all(|c| c.is_uppercase()) && last.chars().filter(|&c| c == '.').count() == letters.len() && !last.starts_with('.');
    initial.then_some(Abbrev::Name)
}

#[cfg(test)]
fn continues(prev: &str, next: &str) -> bool {
    continues_strongly(prev, next) || continues_weakly(prev, next)
}

/// Text that cannot end a paragraph: it stops on a comma, semicolon or hyphen,
/// inside brackets, or on a word that needs a following one (English).
fn open_end(t: &str) -> bool {
    let t = t.trim_end();
    if t.ends_with([',', ';', '(', '[', '–', '—']) || t.chars().filter(|&c| c == '(').count() > t.chars().filter(|&c| c == ')').count() {
        return true;
    }
    const WORDS: [&str; 26] = [
        "and", "or", "of", "the", "a", "an", "to", "in", "with", "for", "by", "from", "that", "which", "on", "at", "than", "as", "is", "are", "was", "were", "be", "its", "their", "nor",
    ];
    let last = t.rsplit(char::is_whitespace).next().unwrap_or("");
    WORDS.contains(&last) && t.split_whitespace().count() >= 4
}

/// `next` carries on the sentence `prev` left open: it starts in lowercase or
/// with a comma or semicolon.
fn continues_strongly(prev: &str, next: &str) -> bool {
    let Some(first) = next.trim_start().chars().next() else { return false };
    // A closing bracket ends a citation or a figure reference as often as a
    // sentence ("… (figs. 3A, 3B)" + "reveals that …"): the next word decides.
    // So does "et al." or an initial ("… a later stage, e.g." is never an end).
    let bracket = prev.trim_end().ends_with(')') || matches!(abbreviation_end(prev), Some(Abbrev::Word | Abbrev::Name));
    (!ends_sentence(prev) || bracket) && !next.starts_with(['\u{3000}', ' ']) && (first.is_lowercase() || matches!(first, ',' | ';'))
}

/// `next` may carry on `prev`: it starts with a CJK character, a digit or an
/// opening bracket, as the next sentence of a note or a list can too; the
/// layout has to confirm it. ("Smith et al." + "(2017) showed…": the year
/// carries on the citation; so does "3B" after "Fig.".)
fn continues_weakly(prev: &str, next: &str) -> bool {
    let Some(first) = next.trim_start().chars().next() else { return false };
    (!ends_sentence(prev) || abbreviation_end(prev).is_some()) && !next.starts_with(['\u{3000}', ' ']) && (is_cjk(first) || first.is_ascii_digit() || matches!(first, '(' | '[' | '、'))
}

/// Whether a text unit starts or ends its column: no other text of the same
/// column lies above (below) it, or only a figure does. Full-width blocks such
/// as an abstract above two columns do not count as the same column.
fn column_edges(units: &[Unit], i: usize) -> (bool, bool) {
    let u = &units[i];
    // A block reaching well beyond the column on either side (an abstract over
    // one and a half columns, a full-width title) is not of the column.
    let same_column = |o: &Unit| {
        let overlap = u.bbox.x1.min(o.bbox.x1) - u.bbox.x0.max(o.bbox.x0);
        let beyond = (u.bbox.x0 - o.bbox.x0).max(o.bbox.x1 - u.bbox.x1);
        overlap > 0.3 * u.bbox.width().min(o.bbox.width()) && beyond <= u.bbox.width() * 0.25
    };
    // Only the running text of the column counts: captions, figure labels,
    // tables and notes above or below it are floats.
    let size = u.size();
    let flow = |o: &Unit| {
        !matches!(o.class, Some(CAPTION | PICTURE | FOOTNOTE | PAGE_HEADER | PAGE_FOOTER | strata_ocr::layout::TABLE))
            && caption_kind(&o.text()).is_none()
            && (o.size() - size).abs() <= size.max(o.size()) * 0.08
    };
    let (mut above, mut below) = (f32::NEG_INFINITY, f32::INFINITY);
    for (j, o) in units.iter().enumerate() {
        if j == i || o.kind != UnitKind::Text || !same_column(o) || !flow(o) {
            continue;
        }
        if o.bbox.y1 <= u.bbox.y0 + 2.0 {
            above = above.max(o.bbox.y1);
        }
        if o.bbox.y0 >= u.bbox.y1 - 2.0 {
            below = below.min(o.bbox.y0);
        }
    }
    let figure_between = |a: f32, b: f32| {
        units.iter().any(|o| {
            let overlap = u.bbox.x1.min(o.bbox.x1) - u.bbox.x0.max(o.bbox.x0);
            o.kind == UnitKind::Figure && overlap > 0.3 * u.bbox.width() && o.bbox.y0 >= a - 2.0 && o.bbox.y1 <= b + 2.0
        })
    };
    let top = above == f32::NEG_INFINITY || figure_between(above, u.bbox.y0);
    let bottom = below == f32::INFINITY || figure_between(u.bbox.y1, below);
    (top, bottom)
}

/// The width of the column a text unit stands in: that of the widest block of running
/// text (two lines or more) above or below it that starts where it does, at the left
/// edge of the column, leaving out blocks that reach over the column beside it (a
/// full-width title or abstract over two columns): those that take in the running text
/// of another column, beside the unit at its height. None without such a block, or if
/// the block right above the unit (below it, at the top of a column) starts elsewhere:
/// a line set in from its column (the source under a quotation, a caption under the
/// legend of a figure) is no line of running text.
fn column_width(units: &[Unit], i: usize) -> Option<f32> {
    let u = &units[i];
    // (Some lines of words: not a narrow block of labels or OCR's reading of a picture.)
    let running = |o: &Unit| o.kind == UnitKind::Text && o.lines.len() >= 2 && o.bbox.width() >= o.size() * 8.0;
    let beside: Vec<RectF> = units
        .iter()
        .enumerate()
        .filter(|&(k, o)| k != i && running(o) && (o.bbox.x1 <= u.bbox.x0 || o.bbox.x0 >= u.bbox.x1) && o.bbox.y0 < u.bbox.y1 && o.bbox.y1 > u.bbox.y0)
        .map(|(_, o)| o.bbox)
        .collect();
    // (Pieces side by side within one column, a formula beside its number, are narrow.)
    let over_columns = |o: &RectF| beside.iter().any(|b| b.x0 >= o.x0 - 1.0 && b.x1 <= o.x1 + 1.0 && b.width() >= o.width() * 0.3);
    let column: Vec<RectF> = units
        .iter()
        .enumerate()
        .filter(|&(j, o)| j != i && running(o) && o.bbox.x0 < u.bbox.x1 && o.bbox.x1 > u.bbox.x0 && !over_columns(&o.bbox))
        .map(|(_, o)| o.bbox)
        .collect();
    let aligned = |o: &RectF| (o.x0 - u.bbox.x0).abs() <= u.size() * 2.0;
    let next = column
        .iter()
        .filter(|o| o.y1 <= u.bbox.y0 + 1.0)
        .max_by(|a, b| a.y1.total_cmp(&b.y1))
        .or_else(|| column.iter().filter(|o| o.y0 >= u.bbox.y1 - 1.0).min_by(|a, b| a.y0.total_cmp(&b.y0)))?;
    if !aligned(next) {
        return None;
    }
    column.iter().filter(|o| aligned(o)).map(|o| o.width()).reduce(f32::max)
}

/// A line set apart from another as a heading is from its text: in a font (by name,
/// without the tag of a subset, "ABCDEF+Times-Bold") that the other line does not use
/// for any character, or all in bold while the other is not.
fn line_apart(head: &RichLine, other: &RichLine, fonts: &[FontInfo]) -> bool {
    let ink = |l: &RichLine| l.chars.iter().filter(|c| !c.c.is_whitespace()).copied().collect::<Vec<_>>();
    let name = |c: &crate::rich::RichChar| fonts.get(c.font as usize).map_or("", |f| f.name.rsplit('+').next().unwrap_or(""));
    let bold = |ink: &[crate::rich::RichChar]| !ink.is_empty() && ink.iter().all(|c| c.bold || fonts.get(c.font as usize).is_some_and(font_bold));
    let (h, o) = (ink(head), ink(other));
    // The font that carries most of the line; of a Japanese line, most of its Japanese
    // (Latin words in it are set in a font of their own, in headings as in the text).
    let cjk = h.iter().any(|c| is_cjk(c.c));
    let own = |c: &&crate::rich::RichChar| !cjk || is_cjk(c.c);
    let main = h.iter().filter(own).map(name).max_by_key(|f| h.iter().filter(own).filter(|c| name(c) == *f).count());
    main.is_some_and(|f| !o.iter().any(|c| name(c) == f)) || (bold(&h) && !bold(&o))
}

/// The first line of a Japanese block set apart from the line under it, as a heading
/// over its paragraph; not the rest of a letter-spaced heading on the same baseline
/// ("IV．試" + "料"), nor a line that stops on a particle in mid-sentence ("…が" +
/// "ある。").
fn japanese_head_over_text(first: &RichLine, next: &RichLine, fonts: &[FontInfo]) -> bool {
    let t = first.text();
    let t = t.trim_end();
    let below = next.bbox.y0 >= (first.bbox.y0 + first.bbox.y1) / 2.0;
    t.chars().any(is_cjk) && below && !t.ends_with(['が', 'を', 'に', 'は', 'の', 'で', 'と', 'も', 'や', 'へ']) && line_apart(first, next, fonts)
}

/// The line of a text unit, below its first, that is a numbered heading run into the
/// block: short, with section numbering, after a line that ends a sentence (in words:
/// not a list number "1." of a doubled text layer), and set apart from that line, as
/// from the line after it, if any.
fn closing_heading_line(u: &Unit, fonts: &[FontInfo], body: f32) -> Option<usize> {
    let apart = |head: &RichLine, other: &RichLine| line_apart(head, other, fonts);
    if matches!(u.class, Some(strata_ocr::layout::TABLE | PICTURE | CAPTION | FOOTNOTE | PAGE_HEADER | PAGE_FOOTER)) {
        return None;
    }
    (1..u.lines.len()).find(|&k| {
        let l = &u.lines[k];
        let t = l.text();
        let t = t.trim();
        !l.vertical
            && l.bbox.x1 < u.bbox.x1 - body * 3.0
            && t.chars().count() <= 60
            && !t.ends_with(['。', '．', ',', '，', '、', ';', '.'])
            && heading_number(t).is_some()
            && ends_sentence(&u.lines[k - 1].text())
            && u.lines[k - 1].text().chars().filter(|c| c.is_alphabetic()).count() >= 2
            && apart(l, &u.lines[k - 1])
            && u.lines.get(k + 1).is_none_or(|n| apart(l, n))
    })
}

/// Whether the first line of a text unit is indented, as a paragraph opens: against
/// the unit's other lines, or, in a unit of one line, against where the lines of the
/// column's other paragraphs on the page most often start.
fn first_line_indented(units: &[Unit], i: usize, body: f32) -> bool {
    let u = &units[i];
    let Some(first) = u.lines.first() else { return false };
    // (From the first ink: an ideographic space indenting a Japanese paragraph has a
    // glyph box at the edge.)
    let x = ink_box(first).x0;
    if u.lines.len() >= 2 {
        let edge = u.lines.iter().map(|l| ink_box(l).x0).fold(f32::INFINITY, f32::min);
        return x - edge > body * 0.6;
    }
    let size = u.size();
    // Paragraphs of the column: in the same type, starting at most a few ems left of
    // the line and reaching well right of it.
    let starts: Vec<f32> = units
        .iter()
        .enumerate()
        .filter(|(j, o)| *j != i && o.kind == UnitKind::Text && o.lines.len() >= 2 && (o.size() - size).abs() <= size * 0.1 && o.bbox.x0 <= x + body * 0.3 && o.bbox.x0 >= x - body * 4.0 && o.bbox.x1 > x + body * 4.0)
        .flat_map(|(_, o)| o.lines.iter().map(ink_box).map(|b| b.x0))
        .collect();
    let edge = starts.iter().copied().max_by_key(|&s| starts.iter().filter(|&&t| (t - s).abs() < body * 0.3).count());
    edge.is_some_and(|e| x - e > body * 0.6 && x - e < body * 4.0)
}

/// A note (footnote, affiliation, correspondence) rather than running text:
/// it opens like one (an affiliation number set as a superscript, a note
/// mark, "Corresponding author", "Received"...) in the front matter or the
/// lower half of the page; or it is set smaller than the running text at the
/// foot of a column, with no running text of that column below it.
fn is_note(u: &Unit, units: &[Unit], i: usize, text: &str, body: f32) -> bool {
    let Some(first) = u.lines.first() else { return false };
    let size = u.size();
    let page_h = units.iter().map(|o| o.bbox.y1).fold(0.0f32, f32::max).max(1.0);
    // (The document's body size: on a first page the abstract, set larger, can
    // hold more text than the running text below it.)
    if caption_kind(text).is_some() || u.lines.len() > 12 || size > body * 1.02 {
        return false;
    }
    let mark = first.chars.first().is_some_and(|c| c.c.is_ascii_digit() && c.size < line_size(first) * 0.8);
    if (mark || note_opening(text)) && u.lines.len() <= 8 {
        return true;
    }
    // An entry of a bibliography that the extractor ran together (it has a year) is small
    // like a note, but has no note's place at the foot of the page. (A numbered one may be
    // a note: "1 Department of…", "3 Ferroan talc… (Chopin, 1981)".)
    if u.refs == refs::Ref::Start && refs::has_year(text) && !text.trim_start().starts_with(|c: char| c.is_ascii_digit()) {
        return false;
    }
    // Running text resumed below a figure starts in the middle of a sentence; a
    // note does not (the type sizes of scanned text are too rough to tell them).
    if text.trim_start().starts_with(char::is_lowercase) {
        return false;
    }
    let low = u.bbox.y0 > page_h * 0.6;
    let smaller = size <= body * 0.94;
    let body_below = units.iter().enumerate().any(|(j, o)| {
        let overlap = u.bbox.x1.min(o.bbox.x1) - u.bbox.x0.max(o.bbox.x0);
        j != i && o.kind == UnitKind::Text && overlap > 0.3 * u.bbox.width().min(o.bbox.width()) && o.bbox.y0 >= u.bbox.y1 - 2.0 && (o.size() - body).abs() <= body * 0.06 && o.lines.len() >= 2
    });
    low && smaller && !body_below
}

/// Where the last paragraph unit sat, for joining a sentence cut by a column,
/// page or figure break that resumes with a capital letter.
struct LastPara {
    node: usize,
    /// It was the last text of its column and its last line ran to the column edge.
    cut_at_edge: bool,
    /// Its last line ran to the right edge of the unit.
    last_full: bool,
    page: u32,
    bbox: RectF,
    /// Type size of its last unit.
    size: f32,
    /// Vertical text: the column its last pieces are in (the part of a column
    /// above a two-line inline note, the note's lines, the part under it).
    slot: RectF,
}

/// Figures and captions of one page left apart by the reading order: each
/// figure caption shown as a paragraph goes to the nearest figure without a
/// caption, above, below or beside it. Small figures without a caption in the
/// top or bottom margin (logos, icons) are dropped. Emptied nodes become empty
/// paragraphs, removed at the end.
fn pair_figures(doc: &mut ReflowDoc, first: usize, node_bbox: &HashMap<usize, RectF>, width: f32, height: f32, title_top: Option<f32>) {
    // Figures (`table` false) or tables (true) without a caption.
    let empty_float = |doc: &ReflowDoc, k: usize, table: bool| match &doc.nodes[k] {
        Node::Figure { image, caption } if caption.is_empty() && !table => Some(doc.images[*image].bbox),
        Node::Table { image, caption, .. } if caption.is_empty() && table => Some(doc.images[*image].bbox),
        _ => None,
    };
    let empty_fig = |doc: &ReflowDoc, k: usize| empty_float(doc, k, false);
    let captions: Vec<(usize, bool)> = (first..doc.nodes.len())
        .filter_map(|k| match &doc.nodes[k] {
            Node::Paragraph { spans } => caption_kind(&spans_text(spans)).map(|t| (k, t)),
            _ => None,
        })
        .collect();
    for (c, table) in captions {
        let Some(cb) = node_bbox.get(&c).copied() else { continue };
        let gap = |f: &RectF| {
            let h_overlap = f.x1.min(cb.x1) - f.x0.max(cb.x0);
            let v_overlap = f.y1.min(cb.y1) - f.y0.max(cb.y0);
            if h_overlap > 0.3 * f.width().min(cb.width()) {
                // Above (preferred) or below the caption.
                if f.y1 <= cb.y0 + 2.0 { Some(cb.y0 - f.y1) } else if f.y0 >= cb.y1 - 2.0 { Some((f.y0 - cb.y1) * 1.2) } else { None }
            } else if v_overlap > 0.3 * f.height().min(cb.height()) {
                // Beside it.
                Some(if f.x1 <= cb.x0 { cb.x0 - f.x1 } else { f.x0 - cb.x1 }.max(0.0) * 1.5)
            } else {
                None
            }
        };
        let best = (first..doc.nodes.len())
            .filter_map(|k| empty_float(doc, k, table).and_then(|f| gap(&f).map(|g| (k, g))))
            .filter(|&(_, g)| g < height * 0.2)
            .min_by(|a, b| a.1.total_cmp(&b.1));
        if let Some((f, _)) = best {
            let spans = match &mut doc.nodes[c] {
                Node::Paragraph { spans } => std::mem::take(spans),
                _ => continue,
            };
            if let Node::Figure { caption, .. } | Node::Table { caption, .. } = &mut doc.nodes[f] {
                *caption = spans;
            }
        }
    }
    // Decoration without a caption: logos and badges in the margins or above the
    // title of the first page, and icons (ORCID, open access, licence) anywhere.
    let page_area = width * height;
    for k in first..doc.nodes.len() {
        if let Some(f) = empty_fig(doc, k)
            && ((f.width() * f.height() < page_area * 0.02 && (f.y1 < height * 0.12 || f.y0 > height * 0.92))
                || f.width() * f.height() < page_area * 0.012
                // A thin strip (a rotated watermark, a rule, a colour bar).
                || f.height() > f.width() * 8.0
                || f.width() > f.height() * 8.0
                || title_top.is_some_and(|t| f.y1 <= t + 2.0))
        {
            doc.nodes[k] = Node::Paragraph { spans: Vec::new() };
        }
    }
}

fn math_fraction(u: &Unit, fonts: &[FontInfo]) -> f32 {
    u.frac(|c| (is_math_char(c.c) || fonts.get(c.font as usize).is_some_and(|f| is_math_font(&f.name))) && c.c != '•')
}

/// LaTeX from the formula model with runs of spacing commands collapsed to one (it
/// pads formulas with dozens of "~"; a run that never ends is cut off at the model's
/// token limit and rejected there); `None` when the model wrote something no formula
/// reads as ([`strata_ocr::formula::garbled`]), where the crop reads better.
fn tidy_latex(l: &str) -> Option<String> {
    const SPACING: [&str; 7] = ["\\qquad", "\\quad", "\\,", "\\;", "\\!", "\\ ", "~"];
    let mut out = String::with_capacity(l.len());
    let mut rest = l;
    let mut run = 0usize;
    while !rest.is_empty() {
        if let Some(s) = SPACING.iter().find(|s| rest.starts_with(*s)) {
            if run == 0 {
                out.push_str(s);
            }
            run += 1;
            rest = &rest[s.len()..];
        } else if rest.starts_with(' ') {
            out.push(' ');
            rest = &rest[1..];
        } else {
            run = 0;
            let c = rest.chars().next().unwrap();
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    Some(out.trim().to_string()).filter(|s| !s.is_empty() && !strata_ocr::formula::garbled(s))
}

/// Japanese in a formula's text: two kana or kanji side by side (spaces between them
/// do not count), or any in a box taller than wide (a column of vertical writing taken
/// for a formula). The formula model reads no Japanese ("ヨ" comes out as "\Xi", "位置"
/// as a matrix of "\sharp"), so the crop reads better. A scan's OCR layer also puts
/// stray kanji into real formulas ("÷禽v 砿" for a sum), which do not count; nor do
/// kanji that OCR puts for math signs ("一" for a minus) or the middle dot.
fn japanese_formula_text(text: &str, bbox: RectF) -> bool {
    let ja = |c: char| matches!(c, '\u{3041}'..='\u{3096}' | '\u{30A1}'..='\u{30FA}' | '\u{3400}'..='\u{4DBF}' | '\u{4E00}'..='\u{9FFF}') && !"一二三十口工卜丶".contains(c);
    let chars: Vec<char> = text.chars().filter(|c| !c.is_whitespace()).collect();
    chars.windows(2).any(|w| ja(w[0]) && ja(w[1])) || (bbox.height() > bbox.width() && chars.iter().any(|&c| ja(c)))
}

/// Words of prose from other lines inside a formula's box: the crop of a unit whose
/// box spans lines of text it does not hold (formula pieces far apart, or inline
/// math gathered from a paragraph). The formula model reads that text into
/// "\mathrm{…}" or invents some. A word is three or more lowercase letters in a
/// text font, not smaller than the formula's own characters (subscripts set apart,
/// "T" with "core", are not prose), whose centres lie in the box.
fn prose_in_box(u: &Unit, page: &RichPage) -> usize {
    let own: std::collections::HashSet<(char, u32, u32)> = u.lines.iter().flat_map(|l| &l.chars).map(|c| (c.c, c.bbox.x0.to_bits(), c.bbox.y0.to_bits())).collect();
    let size = u.size() * 0.8;
    let inside = |c: &crate::rich::RichChar| {
        let (x, y) = ((c.bbox.x0 + c.bbox.x1) / 2.0, (c.bbox.y0 + c.bbox.y1) / 2.0);
        c.size >= size && x >= u.bbox.x0 && x <= u.bbox.x1 && y >= u.bbox.y0 && y <= u.bbox.y1 && !own.contains(&(c.c, c.bbox.x0.to_bits(), c.bbox.y0.to_bits()))
    };
    let mut words = 0;
    for b in &page.blocks {
        let RichBlock::Text { lines, .. } = b else { continue };
        for l in lines {
            let mut run = 0;
            for c in &l.chars {
                if c.c.is_ascii_lowercase() && inside(c) && !page.fonts.get(c.font as usize).is_some_and(|f| is_math_font(&f.name)) {
                    run += 1;
                } else {
                    words += (run >= 3) as usize;
                    run = 0;
                }
            }
            words += (run >= 3) as usize;
        }
    }
    words
}

/// The rows of a table from the lines of its units: lines at one height form a row,
/// their texts (the cells, as MuPDF cuts them) in order from the left, separated by
/// tabs. A cell wrapped onto a second line becomes a row of its own.
fn table_rows(lines: &[&RichLine]) -> Vec<String> {
    let mut lines: Vec<&RichLine> = lines.iter().copied().filter(|l| !l.text().trim().is_empty()).collect();
    lines.sort_by(|a, b| (a.bbox.y0 + a.bbox.y1).total_cmp(&(b.bbox.y0 + b.bbox.y1)));
    let mut rows: Vec<(RectF, Vec<&RichLine>)> = Vec::new();
    for l in lines {
        let cy = (l.bbox.y0 + l.bbox.y1) * 0.5;
        match rows.last_mut() {
            Some((band, v)) if cy > band.y0 && cy < band.y1 && (l.bbox.y1.min(band.y1) - l.bbox.y0.max(band.y0)) > 0.5 * l.bbox.height().min(band.height()) => {
                *band = band.union(&l.bbox);
                v.push(l);
            }
            _ => rows.push((l.bbox, vec![l])),
        }
    }
    rows.into_iter()
        .map(|(_, mut v)| {
            v.sort_by(|a, b| a.bbox.x0.total_cmp(&b.bbox.x0));
            v.iter().map(|l| l.text().trim().replace('◦', "°")).collect::<Vec<_>>().join("\t")
        })
        .collect()
}

/// The image of a page set sideways, turned so that its text reads upright: text
/// running down the page is read after a quarter turn to the left, text running up
/// it after one to the right.
fn turn_upright(im: &mut ReflowImage, text_runs_down: bool) {
    let Ok(img) = image::load_from_memory(&im.png) else { return };
    let turned = if text_runs_down { img.rotate270() } else { img.rotate90() };
    let mut buf = std::io::Cursor::new(Vec::new());
    if turned.write_to(&mut buf, image::ImageFormat::Png).is_ok() {
        im.png = buf.into_inner();
        im.width = turned.width();
        im.height = turned.height();
    }
}

/// Spaces inside a web address removed: a space next to ".", "/", "-", "_" or ":" in
/// a run that starts with "http", "www." or "doi.org" (the tiny gaps of a URL set in a
/// narrow font read as spaces).
fn unspace_address(t: &str) -> String {
    let starts = ["http", "www.", "doi.org"];
    let Some(begin) = starts.iter().filter_map(|s| t.find(s)).min() else { return t.to_string() };
    let (head, tail) = t.split_at(begin);
    let chars: Vec<char> = tail.chars().collect();
    let mut out = String::from(head);
    let glue = |c: char| matches!(c, '.' | '/' | '-' | '_' | ':' | '=' | '?' | '&' | '#');
    let mut inside = true;
    for (k, &c) in chars.iter().enumerate() {
        if c == ' ' && inside {
            let before = chars[..k].iter().rev().find(|c| **c != ' ').copied();
            let after = chars[k + 1..].iter().find(|c| **c != ' ').copied();
            if before.is_some_and(glue) || after.is_some_and(glue) {
                continue;
            }
            // A space with letters on both sides ends the address.
            inside = false;
        }
        out.push(c);
    }
    out
}

/// A label of the article's type or access printed above the title.
fn is_kicker(t: &str) -> bool {
    const KICKERS: [&str; 41] = [
        "open", "open access", "article", "articles", "research article", "research articles", "review article", "original article", "original paper",
        "original research", "research paper", "research papers", "letter", "letters", "review", "reviews", "short communication", "short communications",
        "research letter", "report", "reports", "perspective", "perspectives", "correspondence", "editorial", "brief communication", "rapid communication",
        "full paper", "regular article", "regular paper", "technical note", "discussion", "comment", "reply", "communication", "article in press",
        "accepted manuscript", "article info", "論説", "総説", "短報",
    ];
    let t = t.trim().trim_end_matches([':', '：']).to_lowercase();
    let t = t.split_whitespace().collect::<Vec<_>>().join(" ");
    KICKERS.contains(&t.as_str())
}

/// Ends with an equation number such as "(12)" or "(3a)".
fn has_equation_number(t: &str) -> bool {
    let t = t.trim_end();
    t.ends_with(')')
        && t.rfind('(').is_some_and(|i| {
            let n = &t[i + 1..t.len() - 1];
            !n.is_empty() && n.len() <= 5 && n.chars().any(|c| c.is_ascii_digit()) && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '.')
        })
}

/// A numbered display equation set in the same block as the text around it
/// ("…is given by" / "X = SA (1)" / "where S is…"): the equation's line
/// becomes a unit of its own, so that it can be taken for a formula; the text
/// before and after joins up again as a paragraph.
fn split_equation_lines(units: Vec<Unit>, fonts: &[FontInfo]) -> Vec<Unit> {
    let equation = |l: &RichLine| {
        let t = l.text();
        let t = t.trim();
        let mathy = l.chars.iter().filter(|c| is_math_char(c.c) || fonts.get(c.font as usize).is_some_and(|f| is_math_font(&f.name))).count();
        // (More than the number: an equation number on a line of its own stays
        // with its equation.)
        let before_number = t.rfind('(').map_or("", |i| t[..i].trim());
        has_equation_number(t) && before_number.chars().count() >= 3 && t.chars().count() < 90 && (t.contains('=') || mathy * 5 >= t.chars().count())
    };
    let mut out: Vec<Unit> = Vec::with_capacity(units.len());
    for u in units {
        if u.kind != UnitKind::Text || u.lines.len() < 2 || u.refs != refs::Ref::No || !u.lines.iter().any(|l| equation(l)) {
            out.push(u);
            continue;
        }
        let Unit { lines, class, group, .. } = u;
        let mut part: Vec<RichLine> = Vec::new();
        let flush = |part: &mut Vec<RichLine>, out: &mut Vec<Unit>| {
            if !part.is_empty() {
                let bbox = part.iter().skip(1).fold(part[0].bbox, |a, l| a.union(&l.bbox));
                out.push(Unit { kind: UnitKind::Text, bbox, lines: std::mem::take(part), class, group, refs: refs::Ref::No });
            }
        };
        for l in lines {
            if equation(&l) {
                flush(&mut part, &mut out);
                part.push(l);
                flush(&mut part, &mut out);
            } else {
                part.push(l);
            }
        }
        flush(&mut part, &mut out);
    }
    out
}

/// A display formula is often extracted as several fragments (numerator,
/// radical sign, denominator, equation number). Merge consecutive math-like
/// fragments that sit on neighbouring lines into one unit.
fn merge_display_math(units: Vec<Unit>, fonts: &[FontInfo], body: f32) -> Vec<Unit> {
    let mathish = |u: &Unit| {
        if u.kind != UnitKind::Text || u.lines.len() > 4 || u.refs != refs::Ref::No {
            return false;
        }
        let t = u.text();
        let tiny = t.trim().chars().count() <= 4 && t.chars().any(|c| is_math_char(c) || "√∑∫∏()".contains(c));
        math_fraction(u, fonts) >= 0.2 || tiny || (has_equation_number(&t) && t.chars().count() < 80)
    };
    let mut out: Vec<Unit> = Vec::with_capacity(units.len());
    let mut prev_math = false;
    for u in units {
        let m = mathish(&u);
        if m
            && prev_math
            && let Some(last) = out.last_mut()
        {
            let gap = u.bbox.y0 - last.bbox.y1;
            let overlap_x = u.bbox.x0 < last.bbox.x1 + body * 4.0 && u.bbox.x1 > last.bbox.x0 - body * 4.0;
            if gap < body * 1.6 && overlap_x {
                last.bbox = last.bbox.union(&u.bbox);
                last.lines.extend(u.lines);
                continue;
            }
        }
        prev_math = m;
        out.push(u);
    }
    out
}

/// Whether the layout model is worth running on a page. Feature extraction
/// scans every drawing: a detailed map (hundreds of thousands of paths) takes
/// many seconds for a handful of text lines, which the heuristics handle alone.
fn layout_worth(p: &PageData) -> bool {
    p.rich.blocks.iter().filter(|b| matches!(b, RichBlock::Vector { .. })).count() <= 20_000
}

/// Label the lines of every page with the layout model, on several threads
/// (one for documents whose display lists must not run concurrently).
fn run_layout(model: &strata_ocr::layout::LayoutModel, pages: &mut [PageData], serial: bool, cancel: &AtomicBool, progress: &(dyn Fn(usize) + Sync)) {
    let workers = if serial { 1 } else { std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(1, 8) };
    let next = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);
    let results: Vec<parking_lot::Mutex<Vec<(RectF, usize, usize)>>> = pages.iter().map(|_| parking_lot::Mutex::new(Vec::new())).collect();
    let pages_ref = &*pages;
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= pages_ref.len() || cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    let p = &pages_ref[i];
                    if !p.ocr
                        && layout_worth(p)
                        && let Some(dl) = &p.dl
                    {
                        match crate::layout::analyze_display_list(model, dl, p.rich.width, p.rich.height) {
                            Ok(a) => {
                                // Each line takes the class of its region (the majority of its lines).
                                *results[i].lock() = a
                                    .layout
                                    .groups
                                    .iter()
                                    .enumerate()
                                    .flat_map(|(gi, g)| g.nodes.iter().map(move |&k| (k, g.class, gi)))
                                    .map(|(k, c, gi)| {
                                        let b = a.nodes[k].bbox;
                                        (RectF { x0: b[0], y0: b[1], x1: b[2], y1: b[3] }, c, gi)
                                    })
                                    .collect()
                            }
                            Err(e) => log::warn!("layout analysis of page {}: {e}", p.page + 1),
                        }
                    }
                    progress(done.fetch_add(1, Ordering::Relaxed) + 1);
                }
            });
        }
    });
    // (OCR pages keep the classes their engine gave the lines.)
    for (p, r) in pages.iter_mut().zip(results).filter(|(p, _)| !p.ocr) {
        p.layout = r.into_inner();
    }
}

/// Top and bottom of the body text columns on a vertical page.
fn vertical_text_area(units: &[Unit], body: f32) -> (f32, f32) {
    let cols = units.iter().filter(|u| u.kind == UnitKind::Text && u.lines.iter().all(|l| l.vertical) && (u.size() - body).abs() <= body * 0.15);
    let (mut top, mut bottom) = (f32::INFINITY, f32::NEG_INFINITY);
    for u in cols {
        top = top.min(u.bbox.y0);
        bottom = bottom.max(u.bbox.y1);
    }
    if top > bottom { (0.0, 0.0) } else { (top, bottom) }
}

/// Whether a page is set vertically: as the document (`doc_vertical`) is, unless
/// the page's text runs the other way nearly throughout. Vertical writing counts
/// by its CJK characters (a turned figure label of Latin letters can come out as a
/// vertical line), horizontal by all its characters; turned lines do not count.
/// (In the samples, the pages that turn have at most a fifth of their text in the
/// document's direction: a vertical running head beside horizontal text, a page
/// number, a photograph's caption. Pages with half or more are mixed: vertical
/// columns beside a horizontal box, a vertical newspaper clipping reproduced in a
/// horizontal paper. They keep the document's direction, as do pages with only a
/// short label of the other.)
fn page_direction(p: &RichPage, doc_vertical: bool) -> bool {
    let (mut v, mut h) = (0usize, 0usize);
    for b in &p.blocks {
        if let RichBlock::Text { lines, .. } = b {
            for l in lines {
                if l.vertical {
                    v += l.chars.iter().filter(|c| is_cjk(c.c)).count();
                } else if l.dir[1].abs() <= 0.5 {
                    h += l.chars.iter().filter(|c| !c.c.is_whitespace()).count();
                }
            }
        }
    }
    let (own, other) = if doc_vertical { (v, h) } else { (h, v) };
    if other >= 40 && own * 4 <= other { !doc_vertical } else { doc_vertical }
}

/// The body type of the pages set against the document's direction (the captions of
/// plates, a colophon, the horizontal pages of a picture book), when they hold enough
/// text to tell (else `doc_body`): it is often smaller, and all their text would pass
/// for notes.
fn turned_body_size(pages: &[PageData], page_vertical: &[bool], doc_vertical: bool, doc_body: f32) -> f32 {
    let turned = || pages.iter().zip(page_vertical).filter(|(_, v)| **v != doc_vertical).map(|(p, _)| p);
    let chars: usize = turned().map(|p| page_text(&p.rich).chars().filter(|c| !c.is_whitespace()).count()).sum();
    if chars >= 300 { body_size(turned()) } else { doc_body }
}

/// Whether node `ix` lies on a page not set as `vertical` says (by its anchor's page;
/// `dir_of_page` holds the direction of each page by number).
fn node_turned(anchors: &[(u32, f32)], dir_of_page: &[bool], ix: usize, vertical: bool) -> bool {
    anchors.get(ix).and_then(|a| dir_of_page.get(a.0 as usize)).is_some_and(|&v| v != vertical)
}

/// Runs a page with MuPDF within the time limit; a page that runs past it is run once
/// more without its structure tree (see [`crate::doc::drop_struct_parents`]).
fn run_page<T>(eng: &Engine, page: u32, run: impl Fn() -> Result<T, crate::doc::RunError>) -> Result<T, crate::doc::RunError> {
    match run() {
        Err(crate::doc::RunError::TimedOut(_)) if crate::doc::drop_struct_parents(eng, page as i32) => {
            log::warn!("page {}: MuPDF ran past the time limit; running it again without its structure tree", page + 1);
            run()
        }
        r => r,
    }
}

/// A page's display list (with annotations), within the time limit.
fn page_display_list(eng: &Engine, page: u32, limit: Option<std::time::Duration>) -> Option<mupdf::DisplayList> {
    let pg = eng.load_page(page as i32).ok()?;
    run_page(eng, page, || crate::doc::display_list_within(&pg, true, limit)).ok()
}

fn build(eng: &Engine, opts: &ReflowOptions, progress: &(dyn Fn(usize, usize) + Sync), cancel: &AtomicBool, ocr: &crate::ocr::OcrStore, serial: bool) -> Result<Option<ReflowDoc>, String> {
    let n = eng.page_count().map_err(|e| e.to_string())?.max(0) as usize;
    let total = n * 3;
    // `STRATA_DEBUG_TIMING`: time of each stage on stderr.
    let timing = std::env::var("STRATA_DEBUG_TIMING").is_ok();
    let t_start = std::time::Instant::now();
    // A page that MuPDF cannot run in this time is left out (`ReflowDoc::skipped`).
    let limit = crate::doc::page_time_limit();
    let mut skipped: Vec<(u32, String)> = Vec::new();
    // Pass 1: extraction.
    let mut pages = Vec::with_capacity(n);
    for p in 0..n {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let page = match eng.load_page(p as i32) {
            Ok(page) => page,
            Err(e) => {
                log::warn!("page {}: left out: {e}", p + 1);
                skipped.push((p as u32, e.to_string()));
                continue;
            }
        };
        let b = page.bounds().map_err(|e| e.to_string())?;
        // Without table hunting: it takes the indent of a paragraph's first line
        // for a table column and cuts the first character off into a cell of its
        // own (Japanese text set with an indent), and reflow does not use its grid.
        let mut flags = if std::env::var("STRATA_TABLE_HUNT").is_ok() { reflow_flags() } else { reflow_flags() & !mupdf::TextPageFlags::TABLE_HUNT };
        // MuPDF's segmentation takes time that grows faster than the number of
        // vector paths: a map of 1.9 million paths took 87 s with it and 4 s without.
        // Such pages are pictures; they go without it.
        if content_bytes(&eng, p as i32) > 4 << 20 {
            flags &= !mupdf::TextPageFlags::SEGMENT;
        }
        let tp = match run_page(eng, p as u32, || crate::doc::text_page_within(&page, flags | mupdf::TextPageFlags::COLLECT_VECTORS, limit)) {
            Ok(tp) => tp,
            Err(e) => {
                log::warn!("page {}: left out: {e}", p + 1);
                drops::record(p as u32, "not-extracted", &e.to_string(), RectF::from(b), String::new);
                skipped.push((p as u32, e.to_string()));
                continue;
            }
        };
        let mut rich = RichPage::from_page(&page, &tp, b.width(), b.height());
        if drops::on() {
            for l in rich.blocks.iter().filter_map(|b| if let RichBlock::Text { lines, .. } = b { Some(lines) } else { None }).flatten() {
                let hidden: String = l.chars.iter().filter(|c| c.size < MIN_VISIBLE_SIZE && !c.c.is_whitespace() && !c.c.is_control()).map(|c| c.c).collect();
                if !hidden.is_empty() {
                    drops::record(p as u32, "invisible", "", l.bbox, || hidden);
                }
            }
        }
        drop_invisible_chars(&mut rich);
        // OCR text replaces an unusable text layer; the engine's line classes stand in
        // for the layout model's.
        let mut from_ocr = false;
        let mut ocr_layout = Vec::new();
        if let Some(o) = ocr.get(p as u32)
            && (o.forced || needs_ocr(&rich).is_some())
        {
            rich = o.to_rich(b.width(), b.height());
            ocr_layout = o.layout_classes();
            from_ocr = true;
        }
        normalize_vertical(&mut rich);
        let links = page
            .links()
            .map(|it| {
                it.filter_map(|l| {
                    let target = match l.dest {
                        Some(d) => format!("#page-{}", d.loc.page_number + 1),
                        None if !l.uri.is_empty() => web_uri(l.uri),
                        None => return None,
                    };
                    Some((RectF::from(l.bounds), target))
                })
                .collect()
            })
            .unwrap_or_default();
        let ocr = from_ocr || needs_ocr(&rich).is_some();
        let scan = ocr || scanned_with_text(&rich);
        if scan {
            trim_line_spaces(&mut rich);
        }
        // Code is set in a monospaced font among proportional text. The flag means
        // nothing on a scan (OCR fonts) or when most of the page is monospaced (a
        // typescript): every paragraph came out as code.
        {
            let mut by_font = vec![0usize; rich.fonts.len()];
            for b in &rich.blocks {
                if let RichBlock::Text { lines, .. } = b {
                    for c in lines.iter().flat_map(|l| l.chars.iter()) {
                        if let Some(k) = by_font.get_mut(c.font as usize) {
                            *k += 1;
                        }
                    }
                }
            }
            let total: usize = by_font.iter().sum();
            let mono: usize = rich.fonts.iter().zip(&by_font).filter(|(f, _)| f.monospaced).map(|(_, k)| k).sum();
            if scan || mono * 2 > total {
                for f in &mut rich.fonts {
                    f.monospaced = false;
                }
            }
        }
        // Display lists are made when needed and dropped soon: kept for every page,
        // the images they hold fill MuPDF's store, and every later allocation then
        // scans it (a 27-page paper with large figures took minutes).
        pages.push(PageData { page: p as u32, rich, links, dl: None, ocr, scan, layout: ocr_layout });
        if p % 4 == 0 {
            progress(p + 1, total);
        }
    }
    if timing {
        eprintln!("extraction {:?}", t_start.elapsed());
    }
    let body = body_size(&pages);
    let repeated = repeated_margin_lines(&pages);
    let lex = hyphen::Lexicon::build(pages.iter().map(|p| &p.rich));
    let (mut vchars, mut hchars) = (0usize, 0usize);
    for p in &pages {
        for b in &p.rich.blocks {
            if let RichBlock::Text { lines, .. } = b {
                for l in lines {
                    if l.vertical { vchars += l.chars.len() } else { hchars += l.chars.len() }
                }
            }
        }
    }
    let vertical = vchars > hchars;
    // Each page's own direction (the document's stays the majority, for the HTML):
    // a vertical book has horizontal pages, a horizontal paper may hold a vertical one.
    let page_vertical: Vec<bool> = pages.iter().map(|p| page_direction(&p.rich, vertical)).collect();
    let body_turned = turned_body_size(&pages, &page_vertical, vertical, body);
    // The layout model reads horizontal pages. (And, as before, the vertical pages of a
    // horizontal document, for their pictures only: it reads text in rows.)
    if opts.layout
        && (!vertical || page_vertical.iter().any(|v| !v))
        && let Some(model) = crate::layout::shared_model()
    {
        let t_layout = std::time::Instant::now();
        // In batches, with the display lists of one batch alive at a time.
        let batch = if serial { 1 } else { std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(1, 8) };
        let mut start = 0;
        while start < pages.len() {
            let end = (start + batch).min(pages.len());
            for (k, p) in pages[start..end].iter_mut().enumerate() {
                if !p.ocr && (!vertical || !page_vertical[start + k]) && layout_worth(p) {
                    p.dl = page_display_list(eng, p.page, limit);
                }
            }
            run_layout(&model, &mut pages[start..end], serial, cancel, &|done| progress(n + start + done, total));
            for p in &mut pages[start..end] {
                p.dl = None;
            }
            start = end;
        }
        // (Its text regions on a vertical page cut the columns into pieces and join map
        // labels to them; keeping those that hold no vertical line did no better.)
        for (p, _) in pages.iter_mut().zip(&page_vertical).filter(|(p, v)| **v && !p.ocr) {
            p.layout.retain(|&(_, class, _)| class == PICTURE);
        }
        if timing {
            eprintln!("layout {:?}", t_layout.elapsed());
        }
    }

    // Pass 2: per page layout and classification.
    let mut doc = ReflowDoc { vertical, skipped, ..Default::default() };
    // Another program's OCR text on scanned pages: a poor one is worth reading again.
    let foreign: Vec<String> = pages.iter().filter(|p| p.scan && !p.ocr).map(|p| page_text(&p.rich)).collect();
    doc.ocr_layer = crate::ocrq::LayerQuality::assess_document(&foreign, pages.len());
    let mut title_size = 0.0f32;
    // Vertical text: did the last paragraph column run to the bottom of the text area?
    let mut last_col_full = false;
    // The direction of each page by its number, for the page of a node's anchor.
    let mut dir_of_page = vec![vertical; n];
    for (p, &v) in pages.iter().zip(&page_vertical) {
        dir_of_page[p.page as usize] = v;
    }
    let mut last_para: Option<LastPara> = None;
    // Type size (of the last unit) and page of each paragraph node.
    let mut para_size: HashMap<usize, (f32, u32)> = HashMap::new();
    // The last float caption: its node, type size, box and page (for a caption
    // continued in the next column).
    let mut last_caption: Option<(usize, f32, RectF, u32)> = None;
    // The last heading from the layout model: node, page, box and size, for
    // headings that the extractor split into one block per line.
    let mut last_heading: Option<(usize, u32, RectF, f32)> = None;
    // The body starts at the abstract, the introduction or the first numbered
    // section (or a long paragraph); before it, on the first page, lie the title,
    // authors and affiliations.
    let mut body_started = false;
    // Inside a reference list (its small type at the foot of columns is no note).
    let mut in_refs = false;
    // The reference section (state carried across pages) and the node of its last entry.
    let mut refs = refs::Refs::default();
    let mut ref_node: Option<usize> = None;
    // Unnumbered headings with their node, size, bold, capitals and italic: the
    // level of each comes from the rank of its style among them at the end.
    let mut heading_styles: Vec<(usize, f32, bool, bool, bool)> = Vec::new();
    // The level of the last numbered heading of a scan, for the unnumbered ones under it.
    let mut last_numbered: Option<u8> = None;
    // The title and author lines of the first page, for running heads that repeat them.
    let mut front_marks: Vec<(String, bool)> = Vec::new();
    let covers: Vec<bool> = (0..pages.len()).map(|i| (i < 2 || i + 2 >= pages.len()) && cover_sheet(&pages[i].rich)).collect();
    // The article's first page, where its title is: after any cover sheet.
    let first_page = covers.iter().position(|c| !*c).unwrap_or(0);
    for (pi, p) in pages.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let t_page = std::time::Instant::now();
        let vertical = page_vertical[pi];
        let body = if vertical == doc.vertical { body } else { body_turned };
        if covers[pi] {
            drops::record(p.page, "cover-sheet", "", RectF { x0: 0.0, y0: 0.0, x1: p.rich.width, y1: p.rich.height }, || page_text(&p.rich));
            doc.fill_anchors((p.page, 0.0));
            doc.nodes.push(Node::PageStart { page: p.page });
            doc.fill_anchors((p.page, 0.0));
            progress(2 * n + pi + 1, total);
            continue;
        }
        let drops_mark = drops::mark();
        let (mut units, manuscript) = page_units(p, body, &repeated, pages.len(), opts, vertical);
        let t_units = t_page.elapsed();
        // Double-spaced manuscripts leave a blank line's height between lines.
        let line_gap = if manuscript { body * 1.8 } else { body * 0.6 };
        let rects: Vec<RectF> = units.iter().map(|u| u.bbox).collect();
        let lines: Vec<order::Lines> = units.iter().map(|u| order::Lines { boxes: u.lines.iter().map(ink_box).collect(), size: u.size() }).collect();
        let order = order::reading_order(&rects, &lines, body, vertical, p.scan);
        let mut ordered: Vec<Unit> = Vec::with_capacity(units.len());
        let mut slots: Vec<Option<Unit>> = units.drain(..).map(Some).collect();
        for i in order {
            if let Some(u) = slots[i].take() {
                ordered.push(u);
            }
        }
        if !vertical && std::env::var("STRATA_NO_REFS").is_err() {
            ordered = refs.page(ordered, &refs::Cx { page: p.page, body, height: p.rich.height, scan: p.scan, fonts: &p.rich.fonts, lex: Some(&lex) });
        }
        if !vertical {
            ordered = split_equation_lines(ordered, &p.rich.fonts);
            ordered = merge_display_math(ordered, &p.rich.fonts, body);
        }
        // Running heads that OCR read on a few pages only (on the others it found the
        // head's region but no line in it), too seldom to repeat: a short line at the
        // top of a later page that gives the article's title or its authors.
        if p.ocr && pi > first_page && opts.strip_headers && !front_marks.is_empty() {
            let h = p.rich.height;
            ordered.retain(|u| {
                let t = u.text();
                let head = u.kind == UnitKind::Text && u.lines.len() == 1 && u.bbox.y1 < h * 0.12 && t.chars().count() <= 60 && caption_kind(&t).is_none();
                let drop = head && running_head_of(&t, &front_marks);
                if drop {
                    drops::unit(p.page, "ocr-running-head", "", u);
                }
                !drop
            });
        }
        // A numbered heading that opens a block ("I. はじめに", then the paragraph):
        // a short first line with section numbering becomes a heading of its own.
        let mut forced_heading: Vec<bool> = Vec::with_capacity(ordered.len());
        if !vertical {
            let mut out: Vec<Unit> = Vec::with_capacity(ordered.len());
            for mut u in ordered.drain(..) {
                while u.kind == UnitKind::Text && u.refs == refs::Ref::No && u.lines.len() >= 2 {
                    let first = &u.lines[0];
                    let ft = first.text();
                    let ft = ft.trim();
                    // (Or a full line of a Japanese paper set apart from the text under it:
                    // "4）試料の分析" in bold over its paragraph.)
                    let short = first.bbox.x1 < u.bbox.x1 - body * 3.0 || japanese_head_over_text(first, &u.lines[1], &p.rich.fonts);
                    if !(short && ft.chars().count() <= 60 && heading_number(ft).is_some() && !ft.ends_with(['。', ',', '、', ';', '.'])) {
                        break;
                    }
                    let rest = u.lines.split_off(1);
                    let head = Unit { kind: UnitKind::Text, bbox: u.lines[0].bbox, lines: u.lines, class: u.class, group: u.group, refs: refs::Ref::No };
                    out.push(head);
                    forced_heading.push(true);
                    let bbox = rest.iter().skip(1).fold(rest[0].bbox, |a, l| a.union(&l.bbox));
                    u = Unit { kind: UnitKind::Text, bbox, lines: rest, class: u.class, group: u.group, refs: refs::Ref::No };
                }
                // One further down the block, after a line that ends a sentence, in other
                // fonts than that line ("…を検討する．" + "3-2 試料の分析"): the
                // layout model can put a heading in the region of the paragraph above it.
                loop {
                    let k = if u.kind == UnitKind::Text && u.refs == refs::Ref::No { closing_heading_line(&u, &p.rich.fonts, body) } else { None };
                    let Some(k) = k else {
                        out.push(u);
                        forced_heading.push(false);
                        break;
                    };
                    let mut head = u.lines.split_off(k);
                    let tail = head.split_off(1);
                    let bbox = u.lines.iter().skip(1).fold(u.lines[0].bbox, |a, l| a.union(&l.bbox));
                    let (class, group) = (u.class, u.group);
                    out.push(Unit { kind: UnitKind::Text, bbox, lines: u.lines, class, group, refs: refs::Ref::No });
                    forced_heading.push(false);
                    out.push(Unit { kind: UnitKind::Text, bbox: head[0].bbox, lines: head, class, group, refs: refs::Ref::No });
                    forced_heading.push(true);
                    if tail.is_empty() {
                        break;
                    }
                    let bbox = tail.iter().skip(1).fold(tail[0].bbox, |a, l| a.union(&l.bbox));
                    u = Unit { kind: UnitKind::Text, bbox, lines: tail, class, group, refs: refs::Ref::No };
                }
            }
            ordered = out;
        } else {
            forced_heading.resize(ordered.len(), false);
        }
        // The title of the first page: the most title-like unit in its upper half.
        // What lies above it is the journal's masthead (banners, logos' text).
        let page_title: Option<usize> = (pi == first_page && !vertical)
            .then(|| {
                // The title is followed by its authors; a journal masthead is not.
                let authors_below = |k: usize| ordered[k + 1..].iter().filter(|o| o.kind == UnitKind::Text).take(2).any(|o| is_byline(&o.text()));
                // A scan has no title class: its OCR engine calls every heading a title
                // (a section header here). Its type sizes are estimates, but the title
                // stands out by size more surely than by length: size weighs double.
                // (A CJK character says as much as two Latin ones.)
                let ocr_title = |u: &Unit| p.ocr && u.class == Some(SECTION_HEADER);
                let score = |(k, u): (usize, &Unit)| {
                    let bonus = if u.class == Some(TITLE) || ocr_title(u) { 1.3 } else { 1.0 } * if authors_below(k) { 1.5 } else { 1.0 };
                    if p.scan {
                        let t = u.text();
                        let weight: usize = t.chars().map(|c| if is_cjk(c) { 2 } else { 1 }).sum();
                        u.size() * u.size() * (weight.min(150) as f32).sqrt() * bonus
                    } else {
                        u.size() * (u.text().chars().count().min(150) as f32).sqrt() * bonus
                    }
                };
                let cands = ordered
                    .iter()
                    .enumerate()
                    .filter(|(_, u)| {
                        let t = u.text();
                        let n = t.chars().count();
                        let cjk = t.chars().filter(|&c| is_cjk(c)).count();
                        u.kind == UnitKind::Text
                            && ((10..=300).contains(&n) || (cjk >= 4 && n <= 300))
                            && u.lines.len() <= 6
                            && u.bbox.y0 < p.rich.height * 0.5
                            && (u.class == Some(TITLE) || ocr_title(u) || u.size() >= body * 1.25)
                            && (cjk >= 4 || t.split_whitespace().filter(|w| w.chars().filter(|c| c.is_alphabetic()).count() >= 2).count() >= 2)
                            && caption_kind(&t).is_none()
                            && !is_strong_byline(&t)
                            && !is_boilerplate(&t)
                    })
                    .map(|(k, u)| (k, score((k, u)), u.bbox.y0, authors_below(k)))
                    .collect::<Vec<_>>();
                // Of titles of nearly equal weight (a paper titled in two languages,
                // each followed by its authors), the upper one.
                let best = cands.iter().max_by(|a, b| a.1.total_cmp(&b.1)).copied();
                best.and_then(|(_, max, _, authors)| cands.iter().filter(|c| c.1 >= max * 0.8 && c.3 == authors).min_by(|a, b| a.2.total_cmp(&b.2)).map(|c| c.0))
            })
            .flatten();
        if pi == first_page {
            front_marks.extend(page_title.map(|t| (compact_text(&ordered[t].text()), false)));
            // (Line by line: an author's name can share a block with the dates below it.)
            for u in ordered.iter().filter(|u| u.kind == UnitKind::Text && u.bbox.y0 < p.rich.height * 0.5) {
                if is_byline(&u.text()) {
                    front_marks.push((compact_text(&u.text()), true));
                } else {
                    front_marks.extend(u.lines.iter().map(|l| l.text()).filter(|t| is_byline(t)).map(|t| (compact_text(&t), true)));
                }
            }
        }
        let title_top = page_title.map(|t| ordered[t].bbox.y0);
        let title_size_pt = page_title.map_or(0.0, |t| ordered[t].size());
        if std::env::var("STRATA_DEBUG_UNITS").ok().and_then(|v| v.parse::<u32>().ok()) == Some(p.page + 1) {
            eprintln!("page title: {:?}", page_title.map(|t| ordered[t].text()));
        }
        // `STRATA_DEBUG_UNITS=<page>` (1-based): the ordered units of that page on stderr.
        if std::env::var("STRATA_DEBUG_UNITS").ok().and_then(|v| v.parse::<u32>().ok()) == Some(p.page + 1) {
            for u in &ordered {
                let t = u.text();
                let head: String = t.chars().take(60).collect();
                let tail: String = t.chars().rev().take(30).collect::<Vec<_>>().into_iter().rev().collect();
                eprintln!(
                    "{:?} [{:.0},{:.0},{:.0},{:.0}] lines={} size={:.1} class={:?} group={:?} | {head} … {tail}",
                    u.kind, u.bbox.x0, u.bbox.y0, u.bbox.x1, u.bbox.y1, u.lines.len(), u.size(), u.class.map(|c| strata_ocr::layout::CLASSES[c]), u.group
                );
                // `STRATA_DEBUG_LINES` too: every line with its box.
                if std::env::var("STRATA_DEBUG_LINES").is_ok() {
                    for l in &u.lines {
                        eprintln!("    [{:.0},{:.0},{:.0},{:.0}] {}", l.bbox.x0, l.bbox.y0, l.bbox.x1, l.bbox.y1, l.text());
                    }
                }
            }
        }
        doc.fill_anchors((p.page, 0.0));
        doc.nodes.push(Node::PageStart { page: p.page });
        doc.fill_anchors((p.page, 0.0));
        // This page's display list, for crops: made at the first crop (pages of text
        // alone need none), dropped with the page.
        let page_dl: std::cell::OnceCell<Option<mupdf::DisplayList>> = std::cell::OnceCell::new();
        // The turned text inside a region: `Some(runs down)` when it outweighs the
        // upright text, for a landscape figure set sideways on the page.
        let turned_in = |r: &RectF| -> Option<bool> {
            let (mut up, mut dn, mut upright) = (0usize, 0usize, 0usize);
            for b in &p.rich.blocks {
                if let RichBlock::Text { lines, .. } = b {
                    for l in lines.iter().filter(|l| overlap_frac(&l.bbox, r) > 0.8) {
                        if !l.vertical && l.dir[1].abs() > 0.5 {
                            if l.dir[1] > 0.0 { dn += l.chars.len() } else { up += l.chars.len() }
                        } else {
                            upright += l.chars.len();
                        }
                    }
                }
            }
            (up + dn >= 40 && up + dn > upright * 3).then_some(dn > up)
        };
        let crop = |bbox: RectF, scale: f32, doc: &mut ReflowDoc| -> Option<usize> {
            let dl = page_dl.get_or_init(|| page_display_list(eng, p.page, limit)).as_ref()?;
            let pad = RectF { x0: bbox.x0 - 2.0, y0: bbox.y0 - 2.0, x1: bbox.x1 + 2.0, y1: bbox.y1 + 2.0 };
            let t_crop = std::time::Instant::now();
            let (w, h, png) = render_region_png(dl, pad, scale).ok()?;
            if timing && t_crop.elapsed().as_millis() > 300 {
                eprintln!("  crop {:?} at {scale}: {:?} ({w}x{h}, {} KB)", bbox, t_crop.elapsed(), png.len() / 1024);
            }
            let id = format!("p{}_{}.png", p.page + 1, doc.images.len() + 1);
            doc.images.push(ReflowImage { id, page: p.page, bbox, width: w, height: h, png });
            Some(doc.images.len() - 1)
        };

        // Pages without a usable text layer (scans, fonts lacking ToUnicode) are
        // shown as images until OCR supplies text; so are pages whose text is
        // mostly turned by 90 degrees (landscape tables and figures), which the
        // reading order cannot follow.
        let (mut turned, mut upright, mut turned_lines) = (0usize, 0usize, 0usize);
        // Turned text running down the page (positive) or up it (negative).
        let mut down = 0i64;
        for b in &p.rich.blocks {
            if let RichBlock::Text { lines, .. } = b {
                for l in lines {
                    if !l.vertical && l.dir[1].abs() > 0.5 {
                        turned += l.chars.len();
                        turned_lines += 1;
                        down += if l.dir[1] > 0.0 { l.chars.len() as i64 } else { -(l.chars.len() as i64) };
                    } else {
                        upright += l.chars.len()
                    }
                }
            }
        }
        // (Lines of text or table rows: labels of an upright map are short.)
        let _ = turned_lines;
        let rotated = (!vertical && turned > 200 && turned > upright * 2).then(|| "横向きに組まれたページ（表・図）".to_string());
        let sideways = rotated.is_some();
        // A text layer over a scan (not ours) too poor to read: mostly garbage from
        // figures or a bad recognition. The page image reads better.
        let poor = (p.scan && !p.ocr && ocr_layer_quality(&p.rich) < 0.4).then(|| "OCR テキスト層の品質が低いページ".to_string());
        if let Some(reason) = needs_ocr(&p.rich).or(rotated).or(poor) {
            let full = RectF { x0: 0.0, y0: 0.0, x1: p.rich.width, y1: p.rich.height };
            // (The whole text layer, in place of what the units above dropped.)
            drops::truncate(drops_mark);
            drops::record(p.page, "page-image", &reason, full, || page_text(&p.rich));
            if let Some(img) = crop(full, opts.image_scale, &mut doc) {
                if sideways {
                    turn_upright(&mut doc.images[img], down > 0);
                }
                doc.nodes.push(Node::PageImage { image: img, reason });
            }
            doc.fill_anchors((p.page, 0.0));
            progress(2 * n + pi + 1, total);
            continue;
        }

        let mut last_anchor = (p.page, 0.0f32);
        let first_node = doc.nodes.len();
        // Box of each node made on this page (the unit it came from).
        let mut node_bbox: HashMap<usize, RectF> = HashMap::new();
        let mut pending: Option<(usize, RectF)> = None;
        let mut i = 0;
        while i < ordered.len() {
            if let Some((start, b)) = pending.take() {
                for k in start..doc.nodes.len() {
                    node_bbox.entry(k).or_insert(b);
                }
            }
            pending = Some((doc.nodes.len(), ordered[i].bbox));
            let u = &ordered[i];
            // Nodes created for this unit start at its top edge.
            doc.fill_anchors(last_anchor);
            last_anchor = (p.page, if vertical { 0.0 } else { u.bbox.y0 });
            if u.kind == UnitKind::Figure {
                // Caption right after (or before) the figure.
                let mut caption = Vec::new();
                if let Some(next) = ordered.get(i + 1)
                    && next.kind == UnitKind::Text
                    && caption_kind(&next.text()) == Some(false)
                {
                    caption = spans_of(next, &p.rich.fonts, &p.links, vertical, p.scan, &lex);
                    // A caption set inside the figure's frame: the crop stops above it.
                    let mut bbox = u.bbox;
                    if overlap_frac(&next.bbox, &u.bbox) > 0.8 && next.bbox.y0 > u.bbox.y0 + u.bbox.height() * 0.5 {
                        bbox.y1 = next.bbox.y0 - 2.0;
                    }
                    if let Some(img) = crop(bbox, opts.image_scale, &mut doc) {
                        if let Some(down) = turned_in(&u.bbox) {
                            turn_upright(&mut doc.images[img], down);
                        }
                        doc.nodes.push(Node::Figure { image: img, caption });
                        last_caption = Some((doc.nodes.len() - 1, next.size(), next.bbox, p.page));
                    } else {
                        drops::unit(p.page, "caption-of-failed-crop", "", next);
                    }
                    i += 2;
                    continue;
                }
                if let Some(img) = crop(u.bbox, opts.image_scale, &mut doc) {
                    if let Some(down) = turned_in(&u.bbox) {
                        turn_upright(&mut doc.images[img], down);
                    }
                    doc.nodes.push(Node::Figure { image: img, caption });
                }
                i += 1;
                continue;
            }
            let text = u.text();
            let size = u.size();
            // Glyphs of a badge or icon font, all undecodable.
            if chars::is_junk(&text) {
                drops::unit(p.page, "junk-glyphs", "", u);
                i += 1;
                continue;
            }
            // OCR's reading of a figure's lettering: a few lines of the same words over
            // and over, no Japanese.
            if p.ocr && u.lines.len() <= 3 && !text.chars().any(is_cjk) && repetitive(&text) {
                drops::unit(p.page, "ocr-figure-lettering", "", u);
                i += 1;
                continue;
            }
            // Entries of a table of contents or an index: a list item each.
            if u.refs == refs::Ref::Item {
                doc.nodes.push(Node::ListItem { spans: spans_of(u, &p.rich.fonts, &p.links, vertical, p.scan, &lex) });
                last_para = None;
                i += 1;
                continue;
            }
            // Entries of a reference list: a paragraph each. The rest of an entry
            // that a column or page break cut joins it.
            if matches!(u.refs, refs::Ref::Entry | refs::Ref::Cont) {
                let spans = spans_of(u, &p.rich.fonts, &p.links, vertical, p.scan, &lex);
                match ref_node {
                    Some(ix) if u.refs == refs::Ref::Cont && matches!(doc.nodes.get(ix), Some(Node::Paragraph { .. })) => {
                        if let Node::Paragraph { spans: prev } = &mut doc.nodes[ix] {
                            let cjk = spans_text(prev).chars().last().is_some_and(is_cjk) || text.trim_start().chars().next().is_some_and(is_cjk);
                            if !cjk && !join_hyphenated(prev, &text, &lex) {
                                prev.push(Span { text: " ".into(), style: Style::default(), link: None });
                            }
                            prev.extend(spans);
                        }
                    }
                    _ => {
                        doc.nodes.push(Node::Paragraph { spans });
                        ref_node = Some(doc.nodes.len() - 1);
                    }
                }
                last_para = None;
                i += 1;
                continue;
            }
            let in_front = pi == first_page && !body_started;
            // The masthead above the title of the first page, and publisher
            // boilerplate: notes, outside the running text.
            // (Text above the title set larger than it is part of the title, unless
            // it is a short banner: a title split in pieces, or a wrong pick.)
            let masthead = title_top.is_some_and(|top| {
                Some(i) != page_title && u.bbox.y1 <= top + 2.0 && (size < title_size_pt * 0.95 || (text.split_whitespace().count() <= 5 && !text.chars().any(is_cjk)))
            });
            if masthead || is_boilerplate(&text) {
                doc.nodes.push(Node::Footnote { spans: spans_of(u, &p.rich.fonts, &p.links, vertical, p.scan, &lex) });
                i += 1;
                continue;
            }
            // A table without a caption here (continued from the page before, or its
            // caption elsewhere): the model's table units that are not running text.
            if !vertical && u.class == Some(strata_ocr::layout::TABLE) && !prose_like(&text) && caption_kind(&text).is_none() {
                let mut j = i;
                let mut region = u.bbox;
                let mut row_lines: Vec<&RichLine> = Vec::new();
                while let Some(t) = ordered.get(j) {
                    let table_unit = t.kind == UnitKind::Text && t.class == Some(strata_ocr::layout::TABLE) && !prose_like(&t.text()) && caption_kind(&t.text()).is_none();
                    let figure_inside = t.kind == UnitKind::Figure && overlap_frac(&t.bbox, &region.union(&t.bbox)) > 0.0 && t.bbox.y0 < region.y1 + body * 2.0;
                    if !(table_unit || (j > i && figure_inside)) {
                        break;
                    }
                    region = region.union(&t.bbox);
                    row_lines.extend(t.lines.iter());
                    j += 1;
                }
                let rows = crate::table::grid_rows(&p.rich, &row_lines, region).unwrap_or_else(|| table_rows(&row_lines));
                if let Some(img) = crop(region, opts.image_scale, &mut doc) {
                    doc.nodes.push(Node::Table { image: img, caption: Vec::new(), rows });
                    i = j;
                    continue;
                }
            }
            // Running text that happens to start with "Table 2 summarizes..." is no
            // caption: with the layout model, a table caption must lead into a table.
            let running_text = matches!(u.class, Some(strata_ocr::layout::TEXT | strata_ocr::layout::LIST_ITEM));
            let leads_to_table = ordered[i + 1..].iter().take(3).any(|n| n.kind == UnitKind::Figure || n.class == Some(strata_ocr::layout::TABLE));
            match caption_kind(&text).filter(|&table| !(running_text && table && !leads_to_table)) {
                Some(true) => {
                    // Table: caption, then small-font units until body text resumes.
                    let caption = spans_of(u, &p.rich.fonts, &p.links, vertical, p.scan, &lex);
                    let mut j = i + 1;
                    let mut region: Option<RectF> = None;
                    let mut row_lines: Vec<&RichLine> = Vec::new();
                    let mut caption = caption;
                    // (Whether the table's region from the OCR engine is in.)
                    let mut ocr_region = false;
                    // (The top of a heading that ends the table.)
                    let mut heading_top: Option<f32> = None;
                    while let Some(t) = ordered.get(j) {
                        // The sentence after a bare "Table 1" label is the rest of the caption.
                        if j == i + 1
                            && t.kind == UnitKind::Text
                            && t.class != Some(strata_ocr::layout::TABLE)
                            && rest_of_caption(
                                &text,
                                &t.text(),
                                t.lines.len(),
                                t.size() < body * 0.97,
                                ordered[j + 1..].iter().take(2).any(|n| n.kind == UnitKind::Figure || n.class == Some(strata_ocr::layout::TABLE)),
                                (u.bbox.x1.min(t.bbox.x1) - u.bbox.x0.max(t.bbox.x0)) >= u.bbox.width().min(t.bbox.width()) * 0.5
                                    || ((t.bbox.y0 - u.bbox.y0).abs() <= body && t.bbox.x0 >= u.bbox.x1 - 2.0),
                            )
                        {
                            caption.push(Span { text: " ".into(), style: Style::default(), link: None });
                            caption.extend(spans_of(t, &p.rich.fonts, &p.links, vertical, p.scan, &lex));
                            j += 1;
                            continue;
                        }
                        if t.kind == UnitKind::Figure {
                            // A figure with a caption of its own, or well apart from the
                            // table, is the next float, not part of the table.
                            let own_caption = ordered.get(j + 1).is_some_and(|n| n.kind == UnitKind::Text && caption_kind(&n.text()) == Some(false));
                            let apart = region.is_some_and(|r: RectF| t.bbox.y0 - r.y1 > body * 2.0 || r.y0 - t.bbox.y1 > body * 2.0);
                            if own_caption || apart {
                                break;
                            }
                            region = Some(region.map_or(t.bbox, |r| r.union(&t.bbox)));
                            ocr_region = true;
                            j += 1;
                            continue;
                        }
                        // The table ends where running text resumes (cells can be set at
                        // body size: the text decides, and the layout model's table class).
                        let s = t.size();
                        let tt = t.text();
                        let running = t.class != Some(strata_ocr::layout::TABLE) && s >= body * 0.97 && t.lines.len() >= 2 && prose_like(&tt);
                        // (OCR sizes are estimates: on an OCR page a paragraph of running
                        // text outside every region the engine found is past the table, once
                        // the table's region is in. A table of text alone has none.)
                        let running = running
                            || (p.ocr
                                && ocr_region
                                && t.class == Some(strata_ocr::layout::TEXT)
                                && t.lines.len() >= 2
                                && !ordered.iter().any(|f| f.kind == UnitKind::Figure && overlap_frac(&t.bbox, &f.bbox) > 0.5))
                            // (A table of text alone, set in columns: a paragraph whose lines
                            // run far wider than the table's rows is the running text below it.)
                            || (p.ocr && t.class == Some(strata_ocr::layout::TEXT) && t.lines.len() >= 2 && row_lines.len() >= 5 && {
                                let widest = row_lines.iter().map(|l| l.bbox.width()).fold(0.0f32, f32::max);
                                let mut w: Vec<f32> = t.lines.iter().map(|l| l.bbox.width()).collect();
                                w.sort_by(f32::total_cmp);
                                w[w.len() / 2] > widest * 1.5
                            });
                        // (A heading, per the layout model, below the table's text
                        // starts the running text again.)
                        let heading = region.is_some() && matches!(t.class, Some(SECTION_HEADER | TITLE));
                        if heading {
                            heading_top = Some(t.bbox.y0);
                        }
                        if running || heading || caption_kind(&tt).is_some() || (numbered_heading_depth(&tt).is_some() && s >= body * 0.97) {
                            break;
                        }
                        region = Some(region.map_or(t.bbox, |r| r.union(&t.bbox)));
                        row_lines.extend(t.lines.iter());
                        j += 1;
                    }
                    let rows = region.and_then(|r| crate::table::grid_rows(&p.rich, &row_lines, r)).unwrap_or_else(|| table_rows(&row_lines));
                    // (Cut short by a heading, the table's text may stop inside its box:
                    // the picture takes the rules around it, down to the heading.)
                    let picture = match (region, heading_top) {
                        (Some(r), Some(y)) if y > r.y1 => {
                            let e = crate::table::ruled_extent(&p.rich, r, body);
                            Some(RectF { y1: e.y1.min(y), ..e })
                        }
                        _ => region,
                    };
                    match picture.and_then(|r| crop(r, opts.image_scale, &mut doc)) {
                        Some(img) => {
                            doc.nodes.push(Node::Table { image: img, caption, rows });
                            last_caption = Some((doc.nodes.len() - 1, size, u.bbox, p.page));
                        }
                        None => doc.nodes.push(Node::Paragraph { spans: caption }),
                    }
                    i = j;
                    continue;
                }
                Some(false) => {
                    // Figure caption whose figure came earlier: attach if possible.
                    let spans = spans_of(u, &p.rich.fonts, &p.links, vertical, p.scan, &lex);
                    if let Some(Node::Figure { caption, .. }) = doc.nodes.last_mut()
                        && caption.is_empty()
                    {
                        *caption = spans;
                        last_caption = Some((doc.nodes.len() - 1, size, u.bbox, p.page));
                    } else {
                        doc.nodes.push(Node::Paragraph { spans });
                    }
                    i += 1;
                    continue;
                }
                // Panel labels inside a figure that OCR read as captions ("(a) (b) (c)",
                // "(2)", "A'"): the figure shows them.
                None if u.class == Some(CAPTION) && p.ocr && panel_labels(&text) => {
                    drops::unit(p.page, "ocr-panel-labels", "", u);
                    i += 1;
                    continue;
                }
                None if u.class == Some(CAPTION) => {
                    // The rest of a caption ("(b) PPL image of ...") belongs to the float before it.
                    let spans = spans_of(u, &p.rich.fonts, &p.links, vertical, p.scan, &lex);
                    let last = doc.nodes.len().saturating_sub(1);
                    match doc.nodes.last_mut() {
                        Some(Node::Figure { caption, .. } | Node::Table { caption, .. }) => {
                            if !caption.is_empty() && !join_hyphenated(caption, &text, &lex) {
                                caption.push(Span { text: " ".into(), style: Style::default(), link: None });
                            }
                            caption.extend(spans);
                            last_caption = Some((last, size, u.bbox, p.page));
                        }
                        _ => doc.nodes.push(Node::Paragraph { spans }),
                    }
                    i += 1;
                    continue;
                }
                None => {}
            }
            // A caption set across two columns under a wide float: its second part
            // starts beside the first, at the same height and in the same (non-body)
            // type size, while the caption so far stops mid-sentence.
            if !vertical
                && let Some((ix, csize, cbox, cpage)) = last_caption
                && cpage == p.page
                && (size - csize).abs() <= csize * 0.05
                && (size - body).abs() > body * 0.05
                && (u.bbox.y0 - cbox.y0).abs() < csize * 1.5
                && u.bbox.x0 >= cbox.x1 - 1.0
                && !matches!(u.class, Some(TITLE | SECTION_HEADER))
                && let Some(Node::Figure { caption, .. } | Node::Table { caption, .. }) = doc.nodes.get_mut(ix)
                && !caption.is_empty()
                && !ends_sentence(&spans_text(caption))
            {
                let spans = spans_of(u, &p.rich.fonts, &p.links, vertical, p.scan, &lex);
                if !join_hyphenated(caption, &text, &lex) {
                    caption.push(Span { text: " ".into(), style: Style::default(), link: None });
                }
                caption.extend(spans);
                last_caption = Some((ix, csize, cbox.union(&u.bbox), cpage));
                i += 1;
                continue;
            }
            let math = math_fraction(u, &p.rich.fonts);
            let short = text.chars().count() < 160 && u.lines.len() <= 3;
            let bold = u.frac(|c| c.bold || p.rich.fonts.get(c.font as usize).is_some_and(font_bold));
            let italic = u.frac(|c| p.rich.fonts.get(c.font as usize).is_some_and(font_italic));
            let numbered = numbered_heading_depth(&text);
            // Words set in text fonts mean prose with inline math, not a display formula.
            // Only lowercase words count: operator names such as "MultiHead" or
            // "Concat" are capitalised.
            let prose_words = {
                let mut words = 0;
                for l in &u.lines {
                    let (mut run, mut lower_start) = (0, false);
                    for c in &l.chars {
                        let text_font = !p.rich.fonts.get(c.font as usize).is_some_and(|f| is_math_font(&f.name));
                        if c.c.is_ascii_alphabetic() && text_font {
                            if run == 0 {
                                lower_start = c.c.is_ascii_lowercase();
                            }
                            run += 1;
                        } else {
                            words += (run >= 3 && lower_start) as usize;
                            run = 0;
                        }
                    }
                    words += (run >= 3 && lower_start) as usize;
                }
                words
            };
            // On a scan the fonts tell nothing: a short line with "=" and an equation
            // number at its end, without Japanese prose, is a display formula (its OCR
            // text is garbage; the crop reads).
            // (Or without a number, when no word of prose is left: "where x = 2 and…" is text.)
            let scan_equation = p.scan && u.lines.len() <= 3 && text.chars().count() < 120 && text.contains(['=', '＝']) && text.chars().filter(|c| ('\u{3041}'..='\u{3096}').contains(c)).count() < 3 && {
                let numbered = has_equation_number(
                    &text
                        .chars()
                        .map(|c| match c {
                            '（' => '(',
                            '）' => ')',
                            '．' => '.',
                            '０'..='９' => char::from_u32(c as u32 - '０' as u32 + '0' as u32).unwrap_or(c),
                            _ => c,
                        })
                        .collect::<String>(),
                );
                // Words: four letters or more, or three in lower case that name no function.
                const FUNCTIONS: [&str; 13] = ["exp", "log", "sin", "cos", "tan", "erf", "max", "min", "det", "div", "lim", "sup", "inf"];
                let words = text.split(|c: char| !c.is_ascii_alphabetic()).filter(|w| w.len() >= 4 || (w.len() == 3 && w.starts_with(|c: char| c.is_ascii_lowercase()) && !FUNCTIONS.contains(w))).count();
                // (Subscripted names come out of OCR as words too, "Tcore": operators
                // around them still make a formula.)
                let operators = text.chars().filter(|c| matches!(c, '=' | '＝' | '+' | '-' | '−' | '/' | '×' | '·' | '*' | '^' | '<' | '>' | '≤' | '≥' | '±')).count();
                (numbered && text.chars().count() < 80 && words <= 2) || words <= 1 || (operators >= 3 && words <= 4)
            };
            let display_math = (prose_words < 4 && (math >= 0.35 || (math >= 0.12 && has_equation_number(&text) && text.chars().count() < 160)))
                || (prose_words <= 1 && math >= 0.2 && u.lines.len() <= 4)
                || scan_equation;
            if !vertical && display_math && u.lines.len() <= 8 && u.chars() >= 3 {
                if let Some(img) = crop(u.bbox, opts.formula_scale, &mut doc) {
                    let (latex, number) = match &opts.formula {
                        // Text the formula model cannot read is left as the crop.
                        Some(f) if !japanese_formula_text(&text, u.bbox) && prose_in_box(u, &p.rich) < 3 => {
                            let png = &doc.images[img].png;
                            match image::load_from_memory(png).map(|i| i.to_rgb8()).ok().and_then(|i| f.to_latex(&i).ok()) {
                                Some(l) if !l.is_empty() => {
                                    let (body, num) = strata_ocr::formula::split_equation_number(&l);
                                    (tidy_latex(&body), num)
                                }
                                _ => (None, None),
                            }
                        }
                        _ => (None, None),
                    };
                    doc.nodes.push(Node::Formula { image: img, text: text.clone(), latex, number });
                }
                i += 1;
                continue;
            }
            // Author lists carry many superscript affiliation marks.
            let sups = u
                .lines
                .iter()
                .flat_map(|l| {
                    let med = line_size(l);
                    l.chars.iter().filter(move |c| c.size < med * 0.8 && !c.c.is_whitespace())
                })
                .count();
            let short = short && sups <= 2;
            // A heading has a word of two letters, or is a bare section number ("3.2")
            // whose title follows.
            // (Letter-spaced text counts as the words it spells: "a b s t r a c t".)
            let spelled: String = if letter_spaced(&text) { text.chars().filter(|c| !c.is_whitespace()).collect() } else { text.clone() };
            let wordy = spelled.split_whitespace().any(|w| w.chars().filter(|c| c.is_alphabetic()).count() >= 2);
            let number_only = !text.trim().is_empty() && text.trim().chars().all(|c| c.is_ascii_digit() || c == '.');
            let level = if let Some(c) = u.class {
                // The layout model decides what is a heading; size and numbering give the level.
                let number = number_only
                    && ordered.get(i + 1).is_some_and(|n| {
                        matches!(n.class, Some(TITLE | SECTION_HEADER))
                            && n.text().split_whitespace().any(|w| w.chars().filter(|c| c.is_alphabetic()).count() >= 2)
                            && (n.bbox.y0 - u.bbox.y0).abs() < size * 2.0
                    });
                // Large type the model took for running text is still a title.
                // (On a scan only on the first page: elsewhere a tall OCR box is a formula's.)
                let large = c == strata_ocr::layout::TEXT && size >= body * 1.4 && u.lines.len() <= 5 && text.chars().count() < 300 && (!p.ocr || pi == first_page);
                // (On a scan the numbering is surer than the estimated type size.)
                let scan_number = if p.ocr && Some(i) != page_title { heading_number(&text) } else { None };
                if (matches!(c, TITLE | SECTION_HEADER) || large) && (wordy || number) {
                    let level = if let Some(d) = scan_number {
                        (d + 1).min(6)
                    } else if c == TITLE || size >= body * 1.4 {
                        let score = size * (text.chars().count().min(150) as f32).sqrt();
                        if pi == first_page && score > title_size {
                            title_size = score;
                            doc.title = text.trim().to_string();
                        }
                        1
                    } else if size >= body * 1.15 {
                        2
                    } else {
                        numbered.map_or(3, |d| (d + 1).min(6))
                    };
                    Some(level)
                } else {
                    None
                }
            } else if !(wordy || number_only) {
                None
            } else if short && size >= body * 1.4 {
                // Prefer the long title over a large journal banner.
                let score = size * (text.chars().count().min(150) as f32).sqrt();
                if pi == first_page && score > title_size {
                    title_size = score;
                    doc.title = text.trim().to_string();
                }
                Some(1)
            } else if short && size >= body * 1.15 {
                Some(2)
            } else if short && !text.trim_end().ends_with(['.', '。', '．', ',', ';', ':']) && (bold > 0.8 || (italic > 0.8 && numbered.is_some())) {
                Some(match numbered {
                    Some(d) => (d + 1).min(6),
                    None => 3,
                })
            } else {
                None
            };
            // Headings in capitals (older papers), numbered first lines split off above,
            // and the title found for the page.
            let caps = !vertical
                && u.lines.len() <= 2
                && size >= body * 0.7
                && caps_heading(&text)
                && !(p.ocr && repetitive(&text))
                && !matches!(u.class, Some(strata_ocr::layout::TABLE | PICTURE | CAPTION | FOOTNOTE | PAGE_HEADER | PAGE_FOOTER));
            let mut level = level;
            // On a scan, a line of Japanese prose ("この場合も,エネルギーは…") whose OCR box
            // came out tall (fractions, subscripts) is no heading: headings do not pause
            // with a comma after a kana.
            if p.scan && level.is_some() && Some(i) != page_title && text.chars().zip(text.chars().skip(1)).any(|(a, b)| ('\u{3041}'..='\u{3096}').contains(&a) && matches!(b, '、' | '，' | ',')) {
                level = None;
            }
            // Nor OCR garbage from a figure's lettering: words or characters over and
            // over ("FE PT COFFFERE THE THE FORECE FORECE THON…", "縫縫").
            if p.ocr && level.is_some() && Some(i) != page_title && repetitive(&text) {
                level = None;
            }
            // Nor a line that ends a Japanese sentence, or that starts in hiragana (the
            // rest of a sentence at the top of a column: "19)である。"), but for the
            // headings that do ("はじめに", "おわりに").
            if p.scan && level.is_some() && Some(i) != page_title {
                let t = text.trim();
                let body_text = t.trim_start_matches(|c: char| c.is_ascii_digit() || matches!(c, '.' | ')' | '(' | '）' | '（' | '．' | ' '));
                const KANA_HEADINGS: [&str; 7] = ["はじめに", "おわりに", "まえがき", "あとがき", "むすび", "まとめ", "おわり"];
                let kana_start = body_text.starts_with(|c: char| ('\u{3041}'..='\u{3096}').contains(&c)) && !KANA_HEADINGS.iter().any(|h| body_text.starts_with(h));
                if t.ends_with('。') || (kana_start && heading_number(t).is_none()) {
                    level = None;
                }
            }
            // On any page, the end of a Japanese paragraph carried over to the top of a
            // column ("…と考えられる．"), which the layout model can take for a heading:
            // a Japanese heading does not end with a full stop.
            if !p.scan && !vertical && level.is_some() && Some(i) != page_title && japanese_sentence_end(&text) {
                level = None;
            }
            // A column of vertical text running down most of the text area is running
            // text, whatever size an OCR estimated for it: headings are short columns.
            // Nor is a column of more than 30 characters, or one that ends a sentence or
            // stops inside one (a comma, an opening bracket).
            if vertical && level.is_some() && u.lines.iter().all(|l| l.vertical) && text.chars().count() > 12 {
                let (top, bottom) = vertical_text_area(&ordered, body);
                let chars = text.chars().filter(|c| !c.is_whitespace()).count();
                if (bottom > top && u.bbox.height() > (bottom - top) * 0.7) || chars > 30 || text.trim_end().ends_with(['。', '．', '、', '，', '(', '（', '「', '『']) {
                    level = None;
                }
            }
            // The next line of a heading set over several lines (a long title), which
            // alone would not pass for one.
            // (OCR sizes come from the ink of each line: a line of kana or katakana runs
            // smaller than one of kanji in the same type.)
            let size_tolerance = if p.ocr { 0.12 } else { 0.05 };
            let heading_below = last_heading.and_then(|(ix, pg, bbox, hsize)| {
                let Some(Node::Heading { level: hl, .. }) = doc.nodes.get(ix) else { return None };
                // Display type only: a heading at body size is followed by its paragraph.
                (ix + 1 == doc.nodes.len()
                    && pg == p.page
                    && hsize >= body * 1.15
                    && (size - hsize).abs() <= hsize * size_tolerance
                    && u.lines.len() <= 2
                    && text.chars().count() <= 100
                    && !ends_sentence(&text)
                    && u.bbox.y0 >= bbox.y1 - 2.0
                    && u.bbox.y0 - bbox.y1 < size * 1.3
                    && u.bbox.x0 < bbox.x1
                    && u.bbox.x1 > bbox.x0)
                    .then_some(*hl)
            });
            if level.is_none()
                && let Some(hl) = heading_below
            {
                level = Some(hl);
            }
            // On a scan, the standing sections ("文献", "謝辞", "要旨", "Introduction") are
            // sections whatever size OCR estimated for them.
            let standing = p.ocr && level.is_some() && Some(i) != page_title && ((u.lines.len() <= 2 && (refs::is_refs_heading(&text) || is_front_heading(&text) || is_closing_heading(&text))) || (in_front && pi == first_page && level != Some(1)));
            if standing {
                level = Some(2);
            }
            // An unnumbered heading inside a numbered section of a scan sits one level
            // under the section's heading (its OCR size says too little).
            let scan_number = p.ocr && Some(i) != page_title && heading_number(&text).is_some();
            let under_numbered = p.ocr && level.is_some() && !standing && !scan_number && Some(i) != page_title && body_started && last_numbered.is_some() && !forced_heading[i];
            if under_numbered && let Some(n) = last_numbered {
                level = Some((n + 1).min(6));
            }
            if scan_number && let Some(l) = level {
                last_numbered = Some(l);
            }
            if Some(i) == page_title {
                level = Some(1);
                doc.title = text.trim().to_string();
                title_size = f32::MAX;
            } else if forced_heading[i] {
                level = Some(heading_number(&text).map_or(3, |d| (d + 1).min(6)));
            } else if level.is_none() && caps {
                level = Some(heading_number(&text).map_or(2, |d| (d + 1).min(6)));
            } else if level.is_none() && u.lines.len() == 1 && is_front_heading(&text) {
                // A line that is only "Abstract", "Summary", "Keywords"...
                level = Some(2);
            } else if level.is_none() && u.lines.len() <= 2 && refs::is_refs_heading(&text) {
                level = Some(2);
            } else if level.is_none()
                && u.lines.len() == 1
                && numbered_heading_depth(&text).is_some_and(|d| d >= 2)
                && text.chars().count() <= 100
                // The title after the number opens with a capital or a CJK character
                // ("5.6 and greater…" is running text).
                && numbered_title_opening(&text).is_some_and(|c| c.is_uppercase() || is_cjk(c))
                && !text.trim_end().ends_with(['.', ',', ';', ':'])
            {
                // "3.1.3 NW Palawan–Mindoro…": numbering of two levels or more marks a
                // section heading even in the body's type (lists are numbered 1, 2, 3).
                level = numbered_heading_depth(&text).map(|d| (d + 1).min(6));
            } else if level.is_none()
                && u.lines.len() == 1
                && text.chars().count() <= 60
                && !text.trim_end().ends_with(['。', '．', '、', '，', '.', ',', ';', ':'])
                && let Some(d) = japanese_section_number(&text)
            {
                // So does that of a Japanese paper: "3・2 試料の採取", "2-1 地形".
                level = Some((d + 1).min(6));
            }
            // Notes and identifiers are no headings: "Received: …", "Editorial
            // responsibility: …", a DOI.
            let doi = {
                let t = text.trim().to_lowercase();
                t.starts_with("doi") || t.starts_with("https://doi") || (t.starts_with("10.") && t.contains('/') && !t.contains(' '))
            };
            // (A bare label such as "Supplementary Information" stays a heading; a
            // label with a colon, "Citation:", is a sidebar's.)
            let noted = (note_opening(&text) && (text.trim().chars().count() > 30 || text.trim_end().ends_with(':'))) || dates_line(&text);
            if level.is_some() && Some(i) != page_title && !is_front_heading(&text) && (noted || is_boilerplate(&text) || doi) {
                doc.nodes.push(Node::Footnote { spans: spans_of(u, &p.rich.fonts, &p.links, vertical, p.scan, &lex) });
                i += 1;
                continue;
            }
            // Author lines in the front matter are no headings.
            // (Not the next line of a heading, nor a line opening in lowercase: "and
            // Analog Modelling" is the end of a title.)
            if in_front
                && level.is_some()
                && Some(i) != page_title
                && heading_below.is_none()
                && !text.trim_start().starts_with(char::is_lowercase)
                && !is_front_heading(&text)
                && is_byline(&text)
            {
                doc.nodes.push(Node::Paragraph { spans: spans_of(u, &p.rich.fonts, &p.links, vertical, p.scan, &lex) });
                i += 1;
                continue;
            }
            if level.is_some() && (is_front_heading(&text) || heading_number(&text).is_some()) {
                body_started = true;
            }
            if level.is_some() {
                in_refs = is_references_heading(&text);
            }
            // Affiliation lines of the front matter ("a Durham University…", "b Laoshan
            // Laboratory…"), each opening with a raised letter or a digit: one line each,
            // not one paragraph.
            if in_front && level.is_none() && !vertical && u.lines.len() >= 2 && u.lines.len() <= 12 {
                let marked = u
                    .lines
                    .iter()
                    .filter(|l| {
                        let raised = l.chars.iter().find(|c| !c.c.is_whitespace()).is_some_and(|c| c.size < line_size(l) * 0.8 && c.c.is_alphanumeric());
                        let t = l.text();
                        let t = t.trim_start();
                        raised || (t.len() > 3 && t.starts_with(|c: char| c.is_ascii_digit()) && t[1..].starts_with(' '))
                    })
                    .count();
                if marked * 10 >= u.lines.len() * 6 {
                    for l in &u.lines {
                        let one = Unit { kind: UnitKind::Text, bbox: l.bbox, lines: vec![l.clone()], class: u.class, group: u.group, refs: refs::Ref::No };
                        let spans = spans_of(&one, &p.rich.fonts, &p.links, vertical, p.scan, &lex);
                        if !spans.is_empty() {
                            doc.nodes.push(Node::Paragraph { spans });
                        }
                    }
                    last_para = None;
                    i += 1;
                    continue;
                }
            }
            let mut spans = spans_of(u, &p.rich.fonts, &p.links, vertical, p.scan, &lex);
            // Run-in heading: "4.1.1. Porous flow bands  Body text..." in one block.
            if level.is_none() {
                let lead: usize = spans.iter().take_while(|s| s.style.bold || s.style.italic || s.text.trim().is_empty()).count();
                let head: String = spans[..lead].iter().map(|s| s.text.as_str()).collect();
                if lead > 0 && lead < spans.len() && head.chars().count() < 120 && let Some(d) = numbered_heading_depth(&head) {
                    let rest = spans.split_off(lead);
                    let hs = spans.into_iter().map(|mut s| {
                        s.style.bold = false;
                        s.style.italic = false;
                        s
                    });
                    doc.nodes.push(Node::Heading { level: (d + 1).min(6), spans: hs.collect() });
                    spans = rest;
                    if let Some(f) = spans.first_mut() {
                        f.text = f.text.trim_start().to_string();
                    }
                }
            }
            if let Some(level) = level {
                let spans: Vec<Span> = spans
                    .into_iter()
                    .map(|mut s| {
                        s.style.bold = false;
                        s.style.italic = false;
                        s
                    })
                    .collect();
                // "3.2.1" and its title extracted as separate blocks.
                if let Some(Node::Heading { level: pl, spans: ps }) = doc.nodes.last_mut()
                    && spans_text(ps).trim().chars().all(|c| c.is_ascii_digit() || c == '.')
                {
                    let num = spans_text(ps).trim().trim_end_matches('.').to_string();
                    let depth = num.split('.').filter(|s| !s.is_empty()).count() as u8;
                    *pl = (depth + 1).clamp(2, 6);
                    ps.clear();
                    ps.push(Span { text: format!("{num} "), style: Style::default(), link: None });
                    ps.extend(spans);
                } else if let Some((ix, pg, bbox, hsize)) = last_heading
                    && (u.class.is_some() || caps || level == 1 || heading_below.is_some())
                    && ix + 1 == doc.nodes.len()
                    && pg == p.page
                    && (size - hsize).abs() <= hsize * size_tolerance
                    // (A line with a number of its own starts the next heading: "3-1 …"
                    // under "3．…".)
                    && heading_number(&text).is_none()
                    // (On a scan, where boxes and sizes are rough, only a heading that ran
                    // to the right edge of its column, or a line that cannot start one
                    // (in hiragana): not a subheading right under its section's heading.)
                    && (!p.ocr || level == 1 || text.trim_start().starts_with(|c: char| ('\u{3041}'..='\u{3096}').contains(&c)) || {
                        let right = ordered.iter().filter(|o| o.kind == UnitKind::Text && o.lines.len() >= 2 && o.bbox.x0 < bbox.x1 && o.bbox.x1 > bbox.x0).map(|o| o.bbox.x1).fold(f32::MIN, f32::max);
                        right > f32::MIN && bbox.x1 >= right - hsize * 2.0
                    })
                    && ((u.bbox.y0 >= bbox.y1 - 2.0 && u.bbox.y0 - bbox.y1 < size * if level == 1 { 1.3 } else if p.ocr { 1.2 } else { 0.8 } && u.bbox.x0 < bbox.x1 && u.bbox.x1 > bbox.x0)
                        || ((u.bbox.y0 - bbox.y0).abs() < 2.0 && u.bbox.x0 >= bbox.x1 - 1.0 && u.bbox.x0 - bbox.x1 < size * 1.5))
                {
                    // The next line, or the rest of the line, of the same heading.
                    if let Node::Heading { spans: ps, level: hl } = &mut doc.nodes[ix] {
                        let before = spans_text(ps).trim().to_string();
                        // (Japanese lines join without a space.)
                        let cjk = before.chars().last().is_some_and(is_cjk) && spans_text(&spans).trim_start().chars().next().is_some_and(is_cjk);
                        if !cjk {
                            ps.push(Span { text: " ".into(), style: Style::default(), link: None });
                        }
                        ps.extend(spans);
                        // (The title's next line is the title's too.)
                        if *hl == 1 && !before.is_empty() && doc.title == before {
                            doc.title = spans_text(ps).trim().to_string();
                        }
                    }
                    last_heading = Some((ix, p.page, bbox.union(&u.bbox), hsize));
                } else {
                    let spans = spans.into_iter().map(|mut s| {
                        s.text = collapse_letterspacing(&s.text);
                        s
                    });
                    doc.nodes.push(Node::Heading { level: level as u8, spans: spans.collect() });
                    if level >= 2 && numbered.is_none() && !(p.ocr && heading_number(&text).is_some()) && !standing && !under_numbered {
                        heading_styles.push((doc.nodes.len() - 1, size, bold > 0.8, caps, italic > 0.8));
                    }
                    if u.class.is_some() || caps || Some(i) == page_title {
                        last_heading = Some((doc.nodes.len() - 1, p.page, u.bbox, size));
                    }
                }
            } else if u.class == Some(FOOTNOTE)
                // (On OCR pages the engine's classes tell notes, not the estimated sizes.)
                || (!vertical && !in_refs && if p.ocr { dates_line(&text) || (note_opening(&text) && u.bbox.y0 > p.rich.height * 0.75) } else { is_note(u, &ordered, i, &text, body) })
            {
                doc.nodes.push(Node::Footnote { spans });
            } else {
                // An item with a marker of its own ("•", "(a)") starts a list item.
                // (A citation or a symbol in brackets that carries on an open sentence,
                // "(22)", "(dz)", is no list marker.)
                let marked = is_list_marker(&text)
                    && !(text.trim_start().starts_with('(')
                        && doc.nodes.iter().rev().find(|n| !matches!(n, Node::PageStart { .. } | Node::Figure { .. } | Node::Table { .. } | Node::Footnote { .. })).is_some_and(|n| matches!(n, Node::Paragraph { spans } if !ends_sentence(&spans_text(spans)))));
                // An item with text is carried on by the unit after it, across a column or
                // page break, as a paragraph is; a bullet or "(466)" alone is not. (Not in
                // vertical text, where a mark opening a column is as often OCR's reading of a
                // picture.)
                if marked && (vertical || !item_has_text(&text)) {
                    doc.nodes.push(Node::ListItem { spans });
                    i += 1;
                    continue;
                }
                // A numbered item of a list is a paragraph that starts a list item (and is
                // carried on by the unit after it, as any paragraph is).
                let numbered = !marked && !vertical && numbered_item(&ordered, i);
                // Continuation across a column or page break; figures, tables,
                // footnotes and stray captions that interrupt a paragraph are floats
                // and are skipped.
                // Paragraphs in another type size (affiliations, editorial notes,
                // captions the model took for text) interrupt running text like
                // floats: a few of them, on this page or the one before, are skipped.
                let mut skipped = 0;
                let prev = doc
                    .nodes
                    .iter()
                    .enumerate()
                    .rev()
                    .find(|(ix, n)| match n {
                        Node::PageStart { .. } | Node::Figure { .. } | Node::Table { .. } | Node::Footnote { .. } => false,
                        // Captions, and those that `pair_figures` took away, are floats.
                        Node::Paragraph { spans } if spans.is_empty() || caption_kind(&spans_text(spans)).is_some() => false,
                        Node::Paragraph { .. }
                            if !vertical
                                && !p.scan
                                && skipped < 3
                                && para_size.get(ix).is_some_and(|&(s, pg)| pg + 1 >= p.page && (s - size).abs() > s.max(size) * 0.07) =>
                        {
                            skipped += 1;
                            false
                        }
                        _ => true,
                    })
                    .map(|(ix, _)| ix);
                let (at_top, at_bottom) = column_edges(&ordered, i);
                // Vertical text: the next piece of the same column, under a two-line
                // inline note or the note's second line beside its first.
                let same_column = vertical
                    && last_para.as_ref().is_some_and(|l| {
                        Some(l.node) == prev
                            && l.page == p.page
                            && u.bbox.width() <= body * 2.0
                            && l.slot.width() <= body * 2.0
                            && l.slot.x1.min(u.bbox.x1) - l.slot.x0.max(u.bbox.x0) > 0.5 * l.slot.width().min(u.bbox.width())
                            && u.bbox.y0 >= l.bbox.y0 - 1.0
                            // (Close under it: a run-in heading stands a character or so
                            // above the text of its column.)
                            && u.bbox.y0 - l.bbox.y1 < body * 0.8
                    });
                let merge = match prev.map(|ix| &doc.nodes[ix]) {
                    // Text does not run on from a page set in the other direction.
                    _ if prev.is_some_and(|ix| node_turned(&doc.anchors, &dir_of_page, ix, vertical)) => false,
                    // The first lines of an entry, and an item of a list, start a paragraph of their own.
                    _ if u.refs == refs::Ref::Start || numbered || marked => false,
                    // A reference entry is not continued by what follows the list.
                    Some(Node::Paragraph { .. }) if prev == ref_node => false,
                    // A list item carries on only if it holds text: a bullet or "(466)"
                    // alone is followed by a paragraph of its own.
                    Some(Node::ListItem { .. }) if !last_para.as_ref().is_some_and(|l| Some(l.node) == prev) => false,
                    Some(Node::Paragraph { spans: prev_spans } | Node::ListItem { spans: prev_spans }) => {
                        if vertical {
                            let (top, bottom) = vertical_text_area(&ordered, body);
                            // (The first column, the rightmost: the unit may hold several.)
                            let first = u.lines.iter().max_by(|a, b| a.bbox.x1.total_cmp(&b.bbox.x1)).map_or(u.bbox.y0, |l| l.bbox.y0);
                            let indented = first > top + body * 0.5;
                            // Columns only: horizontal lines of a vertical book (a colophon,
                            // a table) have no column top to be indented from.
                            let columns = bottom > top && u.lines.iter().all(|l| l.vertical);
                            // An indented column still carries on a sentence the column
                            // before left open ("…売尽し、"): a quotation set in from the top.
                            // (Without a full stop: open by a comma or bracket, or running text on
                            // either side; two short pieces are entries of a list of books, which
                            // end in names.)
                            let prev_text = spans_text(prev_spans);
                            let open = prev_text.trim_end().ends_with(['、', '，', ',', '（', '(', '「', '『'])
                                || (!ends_sentence(&prev_text) && (prev_text.chars().count() > 20 || text.chars().count() > 20));
                            columns && (same_column || (last_col_full && (!indented || open)))
                        } else {
                            let prev_text = spans_text(prev_spans);
                            // A sentence cut at the edge of a column and resumed at the top
                            // of the next one, even with a capital. Only body text continues
                            // a paragraph: figure labels near a column top are short.
                            let cut = last_para.as_ref().is_some_and(|l| Some(l.node) == prev && l.cut_at_edge);
                            let first_indented = first_line_indented(&ordered, i, body);
                            // Running text by size, or by the layout model (references are set smaller).
                            let bodyish = ((size - body).abs() <= body * 0.1 && (u.lines.len() >= 2 || text.chars().count() >= 40))
                                || matches!(u.class, Some(strata_ocr::layout::TEXT | strata_ocr::layout::LIST_ITEM));
                            // The next lines of the same column, split off by the extractor
                            // (it breaks blocks at a change of font, such as an italic
                            // species name at the start of a line).
                            let adjacent = last_para.as_ref().is_some_and(|l| {
                                Some(l.node) == prev
                                    && l.page == p.page
                                    && l.last_full
                                    && u.bbox.x0 < l.bbox.x1
                                    && u.bbox.x1 > l.bbox.x0
                                    && (u.bbox.x0 - l.bbox.x0).abs() < body
                                    && u.bbox.y0 >= l.bbox.y1 - 2.0
                                    && u.bbox.y0 - l.bbox.y1 < line_gap
                            });
                            // Running text continues in its own type size: a caption or a note
                            // set smaller (or a display line set larger) is no continuation.
                            // OCR sizes are estimates.
                            // A short fragment (the end of a sentence in a math font) is exempt.
                            let fragment = u.lines.len() == 1 && text.chars().count() <= 30;
                            let same_size = p.scan || fragment || last_para.as_ref().is_none_or(|l| Some(l.node) != prev || (l.size - size).abs() <= l.size.max(size) * 0.07);
                            // A CJK character, digit or bracket continues only where the
                            // layout agrees: the next lines of the column, or a column top
                            // after a column cut at its edge.
                            let weak = continues_weakly(&prev_text, &text) && (adjacent || (cut && at_top));
                            // A paragraph cannot end with "and", "of", a comma or an open
                            // bracket: the text at the top of the next column or page (or right
                            // below) carries on whatever its first letter.
                            let open = open_end(&prev_text) && (at_top || adjacent) && bodyish;
                            same_size && (continues_strongly(&prev_text, &text) || weak || open || (!ends_sentence(&prev_text) && !first_indented && bodyish && ((cut && at_top) || adjacent)))
                        }
                    }
                    _ => false,
                };
                // For the next unit: did this one stop at the edge of its column?
                let last_full = match u.lines.last() {
                    Some(l) if u.lines.len() >= 2 => l.bbox.x1 >= u.bbox.x1 - body * 1.5,
                    Some(l) => {
                        let widest = ordered.iter().filter(|o| o.kind == UnitKind::Text).map(|o| o.bbox.width()).fold(0.0f32, f32::max);
                        l.bbox.width() >= widest * 0.8
                    }
                    None => false,
                };
                // (A line alone at the foot of a column, against its own column: a title or
                // an abstract over two columns is wider. Not on a scan, where OCR's lines
                // stand one to a unit, in sizes of their own, among notes and labels.)
                let cut_at_edge = at_bottom
                    && (last_full || (u.lines.len() == 1 && !p.scan && column_width(&ordered, i).is_some_and(|w| u.lines[0].bbox.width() >= w * 0.8)));
                if vertical {
                    let (top, bottom) = vertical_text_area(&ordered, body);
                    // (Its last column, the leftmost.)
                    let last = u.lines.iter().min_by(|a, b| a.bbox.x0.total_cmp(&b.bbox.x0)).map_or(u.bbox.y1, |l| l.bbox.y1);
                    last_col_full = bottom > top && u.lines.iter().all(|l| l.vertical) && last >= bottom - body * 1.5;
                }
                if merge {
                    let idx = prev.unwrap();
                    if let Node::Paragraph { spans: prev } | Node::ListItem { spans: prev } = &mut doc.nodes[idx] {
                        let cjk = spans_text(prev).chars().last().is_some_and(is_cjk);
                        if !cjk && !vertical && !join_hyphenated(prev, &text, &lex) {
                            prev.push(Span { text: " ".into(), style: Style::default(), link: None });
                        }
                        prev.extend(spans);
                    }
                    // A short fragment (math, a last word) keeps the paragraph's size.
                    let size = match &last_para {
                        Some(l) if l.node == idx && u.lines.len() == 1 && text.chars().count() <= 30 => l.size,
                        _ => size,
                    };
                    let slot = match &last_para {
                        Some(l) if same_column => l.slot.union(&u.bbox),
                        _ => u.bbox,
                    };
                    last_para = Some(LastPara { node: idx, cut_at_edge, last_full, page: p.page, bbox: u.bbox, size, slot });
                    para_size.insert(idx, (size, p.page));
                } else {
                    body_started |= !marked && text.chars().count() >= 400;
                    doc.nodes.push(if numbered || marked { Node::ListItem { spans } } else { Node::Paragraph { spans } });
                    last_para = Some(LastPara { node: doc.nodes.len() - 1, cut_at_edge, last_full, page: p.page, bbox: u.bbox, size, slot: u.bbox });
                    para_size.insert(doc.nodes.len() - 1, (size, p.page));
                }
            }
            i += 1;
        }
        if let Some((start, b)) = pending.take() {
            for k in start..doc.nodes.len() {
                node_bbox.entry(k).or_insert(b);
            }
        }
        doc.fill_anchors(last_anchor);
        pair_figures(&mut doc, first_node, &node_bbox, p.rich.width, p.rich.height, title_top);
        if timing {
            eprintln!("page {}: units {:?}, total {:?}", p.page + 1, t_units, t_page.elapsed());
        }
        progress(2 * n + pi + 1, total);
    }
    let last = doc.anchors.last().copied().unwrap_or((0, 0.0));
    doc.fill_anchors(last);
    // Roman section numerals that OCR dropped ("II.火口と…" read ".火口と…"): the number
    // between the headings before and after it that kept theirs.
    {
        let roman = |t: &str| -> Option<usize> {
            let r: String = t.trim_start().chars().take_while(|c| matches!(c, 'I' | 'V' | 'X')).collect();
            const R: [&str; 12] = ["I", "II", "III", "IV", "V", "VI", "VII", "VIII", "IX", "X", "XI", "XII"];
            let after = t.trim_start()[r.len()..].chars().next();
            (matches!(after, Some('.' | '．'))).then(|| R.iter().position(|x| *x == r).map(|k| k + 1)).flatten()
        };
        let heads: Vec<usize> = (0..doc.nodes.len()).filter(|&k| matches!(doc.nodes[k], Node::Heading { level: 2..=6, .. })).collect();
        let texts: Vec<String> = heads.iter().map(|&k| if let Node::Heading { spans, .. } = &doc.nodes[k] { spans_text(spans) } else { String::new() }).collect();
        if texts.iter().filter(|t| roman(t).is_some()).count() >= 2 {
            let mut last = 0usize;
            let mut last_level = 2u8;
            for (j, &k) in heads.iter().enumerate() {
                let t = texts[j].trim_start();
                if let Some(n) = roman(t) {
                    last = n;
                    if let Node::Heading { level, .. } = &doc.nodes[k] {
                        last_level = *level;
                    }
                } else if last > 0 && t.starts_with(['.', '．']) && t[t.chars().next().unwrap().len_utf8()..].trim_start().chars().next().is_some_and(is_cjk) {
                    const R: [&str; 12] = ["I", "II", "III", "IV", "V", "VI", "VII", "VIII", "IX", "X", "XI", "XII"];
                    if let Some(r) = R.get(last)
                        && let Node::Heading { spans, level } = &mut doc.nodes[k]
                        && let Some(first) = spans.first_mut()
                    {
                        let trimmed = first.text.trim_start().to_string();
                        first.text = format!("{r}{trimmed}");
                        *level = last_level;
                        last += 1;
                    }
                }
            }
        }
    }
    // Unnumbered headings: the level from the rank of their style (size first, then
    // bold, capitals, upright) among the document's heading styles, instead of a flat 3.
    // (Those of the pages set against the document's direction, a colophon or the
    // captions of plates, keep theirs: they would shift the levels of the others.)
    heading_styles.retain(|&(ix, ..)| !node_turned(&doc.anchors, &dir_of_page, ix, vertical));
    {
        // (Capitals outrank size and bold: sections in capitals are often set a point
        // smaller than the bold title-case subsections under them.)
        let key = |s: f32, b: bool, c: bool, i: bool| (c, s.round() as u32, b, !i);
        let mut keys: Vec<(bool, u32, bool, bool)> = heading_styles.iter().map(|&(_, s, b, c, i)| key(s, b, c, i)).collect();
        keys.sort_by(|a, b| b.cmp(a));
        keys.dedup();
        if keys.len() >= 2 {
            for &(ix, s, b, c, i) in &heading_styles {
                let rank = keys.iter().position(|k| *k == key(s, b, c, i)).unwrap_or(0) as u8;
                if let Some(Node::Heading { level, .. }) = doc.nodes.get_mut(ix)
                    && *level >= 2
                {
                    *level = (2 + rank).min(5);
                }
            }
        }
    }
    // An equation number on a line of its own after a formula ("(1)", taken for a list
    // item or a paragraph) is the formula's number.
    for i in 1..doc.nodes.len() {
        let text = match &doc.nodes[i] {
            Node::Paragraph { spans } | Node::ListItem { spans } => spans_text(spans).trim().to_string(),
            _ => continue,
        };
        let inner = text.strip_prefix('(').and_then(|t| t.strip_suffix(')')).unwrap_or("");
        if inner.is_empty() || inner.len() > 5 || !inner.starts_with(|c: char| c.is_ascii_digit()) || !inner.chars().all(|c| c.is_ascii_alphanumeric() || c == '.') {
            continue;
        }
        let Some(j) = (0..i).rev().find(|&j| !matches!(doc.nodes[j], Node::PageStart { .. })) else { continue };
        // (Not a second number for LaTeX that has its own "\tag".)
        if let Node::Formula { number, latex, .. } = &mut doc.nodes[j]
            && number.is_none()
            && !latex.as_deref().is_some_and(|l| l.contains("\\tag"))
        {
            *number = Some(inner.to_string());
            doc.nodes[i] = Node::Paragraph { spans: Vec::new() };
        } else if let Node::ListItem { spans } = &mut doc.nodes[i] {
            // (A number whose equation came out as text is text too, not a list.)
            doc.nodes[i] = Node::Paragraph { spans: std::mem::take(spans) };
        }
    }
    // A heading set in bold or italic that the paragraph joining swallowed: at the end
    // of a paragraph ("…shown in Figure 2. **2.1.1. The Global CMT Catalog**"), or a
    // whole short paragraph of its own ("*7.4. The origin of the KIU*").
    let mut i = 0;
    // (Unnumbered candidates only once the body has begun: italic affiliation lines
    // of the front matter look alike.)
    let mut body_started = false;
    while i < doc.nodes.len() {
        if let Node::Heading { level, .. } = &doc.nodes[i]
            && *level >= 2
        {
            body_started = true;
        }
        let Node::Paragraph { spans } = &doc.nodes[i] else {
            i += 1;
            continue;
        };
        let emphasised = |s: &Span| s.style.bold || s.style.italic;
        let text = spans_text(spans);
        let trimmed = text.trim();
        let heading_like = |t: &str| {
            let n = t.chars().count();
            n >= 4 && n <= 110 && !t.ends_with(['.', '。', '．', ',', ';', ':', '，']) && caption_kind(t).is_none() && t.split_whitespace().count() >= 2
        };
        let all = !spans.is_empty() && spans.iter().all(|s| emphasised(s) || s.text.trim().is_empty());
        let numbered = numbered_heading_depth(trimmed);
        // (The next item of a numbered list is no heading: "4. Depth-integrated…" after "3. …".)
        let after_item = (0..i).rev().find(|&j| !matches!(doc.nodes[j], Node::PageStart { .. })).is_some_and(|j| match &doc.nodes[j] {
            Node::ListItem { .. } => true,
            Node::Paragraph { spans } => {
                let t = spans_text(spans);
                let t = t.trim_start();
                let n = t.chars().take_while(|c| c.is_ascii_digit()).count();
                n > 0 && n <= 2 && t[n..].starts_with(['.', ')']) && t[n + 1..].starts_with(' ')
            }
            _ => false,
        });
        let numbered = if after_item { None } else { numbered };
        if all && heading_like(trimmed) && (numbered.is_some() || (body_started && trimmed.chars().count() <= 90 && !trimmed.contains([',', '，']) && trimmed.starts_with(|c: char| c.is_uppercase()) && matches!(doc.nodes.get(i + 1), Some(Node::Paragraph { .. })))) {
            let level = numbered.map_or(4, |d| (d + 1).min(6));
            let spans = spans.iter().cloned().map(|mut s| {
                s.style.bold = false;
                s.style.italic = false;
                s
            });
            doc.nodes[i] = Node::Heading { level, spans: spans.collect() };
            i += 1;
            continue;
        }
        // The trailing emphasised run.
        let tail = spans.iter().rev().take_while(|s| emphasised(s) || s.text.trim().is_empty()).count();
        if tail > 0 && tail < spans.len() {
            let head_text = spans_text(&spans[spans.len() - tail..]);
            let head_text = head_text.trim();
            if numbered_heading_depth(head_text).is_some() && heading_like(head_text) && spans_text(&spans[..spans.len() - tail]).trim_end().ends_with(['.', '。', '．', ')', '）']) {
                let level = numbered_heading_depth(head_text).map_or(3, |d| (d + 1).min(6));
                let mut rest = spans.clone();
                let head: Vec<Span> = rest
                    .split_off(spans.len() - tail)
                    .into_iter()
                    .map(|mut s| {
                        s.style.bold = false;
                        s.style.italic = false;
                        s.text = s.text.trim().to_string();
                        s
                    })
                    .filter(|s| !s.text.is_empty())
                    .collect();
                if let Some(l) = rest.last_mut() {
                    l.text = l.text.trim_end().to_string();
                }
                doc.nodes[i] = Node::Paragraph { spans: rest };
                let anchor = doc.anchors.get(i).copied().unwrap_or((0, 0.0));
                doc.nodes.insert(i + 1, Node::Heading { level, spans: head });
                if i < doc.anchors.len() {
                    doc.anchors.insert(i + 1, anchor);
                }
                i += 2;
                continue;
            }
        }
        i += 1;
    }
    // A page number that got through: a heading of digits, or a paragraph of digits
    // first or last on its page.
    for i in 0..doc.nodes.len() {
        let digits = |spans: &[Span]| {
            let t = spans_text(spans);
            let t = t.trim();
            !t.is_empty() && t.chars().count() <= 4 && t.chars().all(|c| c.is_ascii_digit())
        };
        let edge = i == 0 || matches!(doc.nodes[i - 1], Node::PageStart { .. }) || matches!(doc.nodes.get(i + 1), None | Some(Node::PageStart { .. }));
        match &doc.nodes[i] {
            Node::Heading { spans, .. } if digits(spans) => {
                drops::node(doc.anchors.get(i).copied(), "page-number", &spans_text(spans));
                doc.nodes[i] = Node::Paragraph { spans: Vec::new() };
            }
            Node::Paragraph { spans } if edge && digits(spans) => {
                drops::node(doc.anchors.get(i).copied(), "page-number", &spans_text(spans));
                doc.nodes[i] = Node::Paragraph { spans: Vec::new() };
            }
            _ => {}
        }
    }
    // Article-type labels and badges set like headings around the title ("OPEN",
    // "RESEARCH ARTICLE") are no headings.
    for (k, n) in doc.nodes.iter_mut().enumerate().take(40) {
        if let Node::Heading { spans, .. } = n
            && is_kicker(&spans_text(spans))
        {
            drops::node(doc.anchors.get(k).copied(), "kicker", &spans_text(spans));
            *n = Node::Paragraph { spans: Vec::new() };
        }
    }
    // A heading set in small capitals comes out in lower case ("abstract"): capitalised.
    for n in &mut doc.nodes {
        if let Node::Heading { spans, .. } = n
            && spans_text(spans).chars().all(|c| c.is_ascii_lowercase() || c == ' ')
            && spans_text(spans).split_whitespace().count() <= 4
        {
            for s in spans.iter_mut() {
                let mut out = String::with_capacity(s.text.len());
                let mut start = true;
                for c in s.text.chars() {
                    out.push(if start { c.to_ascii_uppercase() } else { c });
                    start = c == ' ';
                }
                s.text = out;
            }
        }
    }
    // Nodes emptied by `pair_figures`.
    let keep: Vec<bool> = doc.nodes.iter().map(|n| !matches!(n, Node::Paragraph { spans } if spans.is_empty())).collect();
    let mut k = 0;
    doc.nodes.retain(|_| {
        k += 1;
        keep[k - 1]
    });
    let mut k = 0;
    doc.anchors.retain(|_| {
        k += 1;
        keep[k - 1]
    });
    if doc.title.is_empty()
        && let Some(Node::Heading { spans, .. }) = doc.nodes.iter().find(|n| matches!(n, Node::Heading { .. }))
    {
        doc.title = spans_text(spans);
    }
    // (For `STRATA_DEBUG_DROPS`.) Text that shows as a formula's image or LaTeX, or as
    // a table's rows.
    if drops::on() {
        for n in &doc.nodes {
            match n {
                Node::Formula { image, text, latex, .. } => {
                    let im = &doc.images[*image];
                    drops::record(im.page, "formula", if latex.is_some() { "latex" } else { "image" }, im.bbox, || text.clone());
                }
                Node::Table { image, rows, .. } => {
                    let im = &doc.images[*image];
                    drops::record(im.page, "table", "rows", im.bbox, || rows.join("\n"));
                }
                _ => {}
            }
        }
    }
    Ok(Some(doc))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rc(c: char, x0: f32, x1: f32) -> crate::rich::RichChar {
        crate::rich::RichChar { c, bbox: RectF { x0, y0: 0.0, x1, y1: 10.0 }, origin: [x0, 8.0], size: 10.0, font: 0, bold: false, argb: 0 }
    }

    fn text(chars: &[crate::rich::RichChar]) -> String {
        use unicode_normalization::UnicodeNormalization;
        fix_accents(&attach_accents(chars).iter().map(|c| c.c).collect::<String>()).nfc().collect()
    }

    /// A glyph of size `size` at `x`, its origin `drop` below the baseline at y = 8.
    fn on_line(c: char, x: f32, size: f32, drop: f32) -> crate::rich::RichChar {
        let y = 8.0 + drop;
        crate::rich::RichChar { c, bbox: RectF { x0: x, y0: y - size * 0.8, x1: x + size * 0.5, y1: y + size * 0.2 }, origin: [x, y], size, font: 0, bold: false, argb: 0 }
    }

    /// The glyphs marked raised (^) or lowered (_) by the origin rule.
    fn scripts(chars: &[crate::rich::RichChar], dir: [f32; 2], med: f32) -> String {
        let (n, bases) = glyph_baselines(chars, dir, med);
        chars
            .iter()
            .zip(bases)
            .map(|(c, b)| match b.map(|b| raised_or_lowered(c, n, b, med)) {
                Some((true, _)) if c.size < med * 0.8 => format!("^{}", c.c),
                Some((_, true)) if c.size < med * 0.8 => format!("_{}", c.c),
                _ => c.c.to_string(),
            })
            .collect()
    }

    #[test]
    fn superscripts_and_subscripts_by_the_baseline() {
        // "km2" and "CO2": the digit raised by a third of the size, lowered by a sixth.
        let v = [on_line('k', 0.0, 10.0, 0.0), on_line('m', 5.0, 10.0, 0.0), on_line('2', 10.0, 7.0, -3.5)];
        assert_eq!(scripts(&v, [1.0, 0.0], 10.0), "km^2");
        let v = [on_line('C', 0.0, 10.0, 0.0), on_line('O', 6.0, 10.0, 0.0), on_line('2', 12.0, 7.0, 1.5)];
        assert_eq!(scripts(&v, [1.0, 0.0], 10.0), "CO_2");
        // Small capitals sit on the baseline: neither (a surname set as "O" + "KU").
        let v = [on_line('O', 0.0, 10.0, 0.0), on_line('K', 6.0, 7.0, 0.0), on_line('U', 10.0, 7.0, 0.0)];
        assert_eq!(scripts(&v, [1.0, 0.0], 10.0), "OKU");
        // A digit at half size on the baseline reads as a subscript; a paragraph
        // number at 0.63 of the size does not.
        let v = [on_line('H', 0.0, 10.0, 0.0), on_line('2', 7.0, 5.0, 0.0), on_line('O', 10.0, 10.0, 0.0)];
        assert_eq!(scripts(&v, [1.0, 0.0], 10.0), "H_2O");
        let v = [on_line('[', 0.0, 10.0, 0.0), on_line('1', 3.0, 6.3, 0.0), on_line(']', 6.0, 10.0, 0.0), on_line('A', 10.0, 10.0, 0.0)];
        assert_eq!(scripts(&v, [1.0, 0.0], 10.0), "[1]A");
        // An em dash or a bullet from a font set smaller and centred on the line.
        let v = [on_line('a', 0.0, 10.0, 0.0), on_line('—', 5.0, 7.0, -1.9), on_line('•', 12.0, 6.0, -1.3), on_line('\u{F06C}', 16.0, 6.0, -1.9), on_line('b', 20.0, 10.0, 0.0)];
        assert_eq!(scripts(&v, [1.0, 0.0], 10.0), "a—•\u{F06C}b");
        // A mass number before its element: measured from the letter after it.
        let v = [on_line('2', 0.0, 7.0, -3.5), on_line('3', 3.0, 7.0, -3.5), on_line('U', 6.0, 10.0, 0.0)];
        assert_eq!(scripts(&v, [1.0, 0.0], 10.0), "^2^3U");
        // A formula set as one line: the numerator "1.2" sits higher than "A", whose
        // exponent is raised from "A", not from the numerator.
        let v = [on_line('1', 0.0, 10.0, -6.0), on_line('2', 5.0, 10.0, -6.0), on_line('A', 10.0, 10.0, 0.0), on_line('3', 16.0, 7.0, -3.5)];
        assert_eq!(scripts(&v, [1.0, 0.0], 10.0), "12A^3");
        // A minus raised at full size does not carry the exponent's baseline.
        let v = [on_line('1', 0.0, 10.0, 0.0), on_line('0', 5.0, 10.0, 0.0), on_line('−', 10.0, 10.0, -3.5), on_line('3', 15.0, 7.0, -3.5)];
        assert_eq!(scripts(&v, [1.0, 0.0], 10.0), "10−^3");
        // An equation editor set "ε" a little low: its subscript, a little lower
        // still, is measured from the line's baseline.
        let v = [on_line('a', 0.0, 10.0, 0.0), on_line('ε', 5.0, 10.0, 0.5), on_line('m', 10.0, 7.0, 0.8), on_line('=', 15.0, 10.0, 0.0), on_line('2', 20.0, 10.0, 0.0)];
        assert_eq!(scripts(&v, [1.0, 0.0], 10.0), "aε_m=2");
        // A line turned to run up the page: "below" the line is to the right.
        let up = |c: char, y: f32, size: f32, right: f32| crate::rich::RichChar { c, bbox: RectF { x0: 100.0 + right - size * 0.8, y0: y - size * 0.5, x1: 100.0 + right + size * 0.2, y1: y }, origin: [100.0 + right, y], size, font: 0, bold: false, argb: 0 };
        let v = [up('m', 50.0, 10.0, 0.0), up('3', 45.0, 7.0, -3.5), up('a', 40.0, 10.0, 0.0), up('x', 35.0, 7.0, 1.5)];
        assert_eq!(scripts(&v, [0.0, -1.0], 10.0), "m^3a_x");
    }

    #[test]
    fn soft_hyphens_at_line_ends() {
        let lex = hyphen::Lexicon::default();
        let join = |a: &str, b: &str| {
            let mut v = vec![Span { text: a.into(), style: Style::default(), link: None }];
            assert!(join_hyphenated(&mut v, b, &lex));
            v[0].text.clone() + b
        };
        // A word broken by the typesetter.
        assert_eq!(join("the geo\u{AD}", "thermal field"), "the geothermal field");
        assert_eq!(join("the Rift\u{AD}", "Watch network"), "the RiftWatch network");
        // A page range set with U+00AD.
        assert_eq!(join("12, 112\u{AD}", "118."), "12, 112-118.");
    }

    #[test]
    fn a_backquote_beside_a_letter_stays() {
        // "`in`" in a monospaced font: each glyph in a box of its own.
        let v = [rc('`', 0.0, 6.0), rc('i', 6.0, 12.0), rc('n', 12.0, 18.0), rc('`', 18.0, 24.0)];
        assert_eq!(text(&v), "`in`");
    }

    #[test]
    fn a_grave_accent_over_its_letter_is_composed() {
        // TeX's \`a: the accent is drawn over the letter, before or after it in the text.
        let v = [rc('`', 0.5, 4.5), rc('a', 0.0, 5.0), rc('b', 5.0, 10.0)];
        assert_eq!(text(&v), "àb");
        let v = [rc('t', 0.0, 4.0), rc('a', 4.0, 9.0), rc('`', 4.5, 8.5), rc(' ', 9.0, 12.0), rc('d', 12.0, 17.0)];
        assert_eq!(text(&v), "tà d");
        // Other spacing accents keep the old rule.
        let v = [rc('\u{00B4}', 0.0, 4.0), rc('e', 4.0, 9.0)];
        assert_eq!(text(&v), "é");
    }

    #[test]
    fn numbered_items() {
        assert_eq!(item_number("3. Internal velocity in the beds."), Some(3));
        assert_eq!(item_number("4) Reflector continuity"), Some(4));
        assert_eq!(item_number("12.5 mm wide"), None);
        assert_eq!(item_number("2010. A year"), None);
        assert_eq!(item_number("1. "), None);
        assert_eq!(item_number("Figure 3. Something"), None);
        // A numbered reference is no item of this kind.
        assert_eq!(item_number("1. R. S. J. Sparks, J. Volcanol. Geotherm. Res. 3, 1–37 (1978)."), None);
        assert_eq!(item_number("2. Smith, J., 2001, Title of the paper. Journal 1, 2-3."), None);
    }

    #[test]
    fn items_with_text() {
        // An item that holds text is carried on like a paragraph.
        assert!(item_has_text("• The first point of the list"));
        assert!(item_has_text("(a) Lava flows of the"));
        assert!(item_has_text("・観測の方法"));
        // A bare marker, or a number in brackets alone, is not.
        assert!(!item_has_text("•"));
        assert!(!item_has_text("• "));
        assert!(!item_has_text("(466)"));
        assert!(!item_has_text("(2a) 3.5"));
        // A subtitle between dashes is no item to carry on.
        assert!(!item_has_text("– A subtitle of the paper –"));
        // Nor is an equation with its number in front.
        assert!(!item_has_text("(4) D = Cr/Cw"));
        assert!(!item_has_text("– (x0, x1) -- min Nx - Ny (10)"));
    }

    #[test]
    fn heading_numbers() {
        assert_eq!(numbered_heading_depth("3. Methods"), Some(1));
        assert_eq!(numbered_heading_depth("3.1. Thin section microscopy"), Some(2));
        assert_eq!(numbered_heading_depth("3.1 Thin"), Some(2));
        assert_eq!(numbered_heading_depth("2024 was"), Some(1));
        assert_eq!(numbered_heading_depth("12,3 mm"), None);
        // Japanese titles right after the number (as OCR reads "１．はじめに").
        assert_eq!(numbered_heading_depth("1.はじめに"), Some(1));
        assert_eq!(numbered_heading_depth("2.1伊豆大島の地質"), Some(2));
        assert_eq!(numbered_heading_depth("1986年伊豆大島噴火は"), None);
        assert_eq!(numbered_heading_depth("3.5倍に達した"), None);
        assert_eq!(numbered_heading_depth("4.個々の噴火事件"), Some(1));
        assert_eq!(numbered_heading_depth("2.1A火口噴出物"), Some(2));
        assert_eq!(numbered_heading_depth("3.1986年噴火の開始まで"), Some(1));
        assert_eq!(numbered_heading_depth("2. 1986 年噴火による火口"), Some(1));
        assert_eq!(numbered_heading_depth("3.5A at 10 V"), None);
        assert_eq!(heading_number("(1)A火口とその噴出物"), Some(2));
        assert_eq!(heading_number("（2）B・C火口列の配列"), Some(2));
        assert_eq!(heading_number("(22)"), None);
        assert_eq!(heading_number("(5)1986年11月噴火以後の状況"), Some(2));
        assert_eq!(heading_number("(1) Massive (ungraded) sand"), None);
        assert_eq!(heading_number("a.海嶺中軸部の単成火山"), Some(2));
        assert_eq!(heading_number("a. the first sample"), None);
        assert_eq!(heading_number("2-1地形"), Some(2));
        assert_eq!(heading_number("2-1. 琉球列島に漂着した軽石"), Some(2));
        assert_eq!(heading_number("3-4日後に"), None);
        assert!(dates_line("(1988年1月5日受付,1988年3月18日受理)"));
        assert!(panel_labels("(a) (b) (c)"));
        assert!(repetitive("縫縫"));
        assert!(repetitive("FE PT COFFFERE THE THE FORECE FORECE THON THON THE THON THON THON"));
        assert!(!repetitive("溶岩湖の形成と溢流"));
        assert!(!repetitive("Fall unit and Eruption unit of the 1977 eruption"));
        assert!(panel_labels("A'"));
        assert!(!panel_labels("(a) Location map"));
        assert_eq!(heading_number("19)である。"), None);
        assert_eq!(heading_number("1)1986年11～12月の山頂噴火"), Some(2));
        assert_eq!(heading_number("I.はじめに"), Some(1));
        assert_eq!(heading_number("IV．考察"), Some(1));
        assert!(dates_line("(Received July 13,1992; Revised June 17, 1993)"));
    }

    #[test]
    fn title_after_a_section_number() {
        assert_eq!(numbered_title_opening("3.1.3 NW Palawan"), Some('N'));
        assert_eq!(numbered_title_opening("5.6 and greater"), Some('a'));
        assert_eq!(numbered_title_opening("2.1 伊豆大島の地質"), Some('伊'));
        // Without a space between the number and a Japanese title.
        assert_eq!(numbered_title_opening("2.1伊豆大島の地質"), Some('伊'));
        assert_eq!(numbered_title_opening("2.1A火口噴出物"), Some('A'));
        assert_eq!(numbered_title_opening("2.1以上の値を示す"), None);
        assert_eq!(numbered_title_opening("3.2"), None);
    }

    #[test]
    fn japanese_bylines() {
        assert!(is_byline("曽屋龍典*1阪口圭一*3宇都浩三*5中野俊*2星住英夫*6"));
        assert!(is_byline("遠藤邦彦・千葉達朗・宮地直道"));
        assert!(is_byline("中野 俊*  山元孝広*"));
        assert!(!is_byline("伊豆大島火山1986年の噴火の経過と噴出物"));
        assert!(!is_byline("1986年伊豆大島噴火による地形変化と噴出物量の計測"));
    }

    #[test]
    fn ocr_powers() {
        let sp = |t: &str| ocr_superscripts(Span { text: t.into(), style: Style::default(), link: None }).iter().map(|s| if s.style.sup { format!("^{}", s.text) } else { s.text.clone() }).collect::<String>();
        assert_eq!(sp("about 7.9×107 tons"), "about 7.9×10^7 tons");
        assert_eq!(sp("about 6 x 104 tons"), "about 6 x 10^4 tons");
        assert_eq!(sp("0.053km3,7900万t"), "0.053km^3,7900万t");
        assert_eq!(sp("1000万m3と見積られる"), "1000万m^3と見積られる");
        assert_eq!(sp("×1000 and 2×105.5"), "×1000 and 2×105.5");
        assert_eq!(sp("50 m meshes, LBIII, m3a"), "50 m meshes, LBIII, m3a");
    }

    #[test]
    fn captions() {
        assert_eq!(caption_kind("Fig. 1. Location"), Some(false));
        assert_eq!(caption_kind("Table 2"), Some(true));
        assert_eq!(caption_kind("Tables are"), None);
        assert_eq!(caption_kind("図3 地質図"), Some(false));
        assert_eq!(caption_kind("Figure 4 shows spectrograms"), None);
        assert_eq!(caption_kind("Table 2 summarizes the data"), None);
        assert_eq!(caption_kind("Figure 2. volcanoes for five sets"), Some(false));
        assert_eq!(caption_kind("Fig. 1a Map of the flow"), Some(false));
        assert_eq!(caption_kind("Table 1 (continued)"), Some(true));
        assert_eq!(caption_kind("Fig.8(a)に求められたバックスリップ量"), None);
        assert_eq!(caption_kind("表風化でできたものだから"), None);
        assert_eq!(caption_kind("図のように"), None);
        assert_eq!(caption_kind("表１ 主な火山"), Some(true));
        assert_eq!(caption_kind("図一四 大島"), Some(false));
        assert_eq!(caption_kind("第3表 化学組成"), Some(true));
        assert_eq!(caption_kind("Fig. 8. 求められたバックスリップ量"), Some(false));
    }

    #[test]
    fn the_rest_of_a_table_caption() {
        let long = "Masses of the samples taken in this study from the three sites of the survey, with the volume of each sample and the method used to weigh it.";
        // The sentence after a bare label.
        assert!(rest_of_caption("Table 1", "Masses of the samples.", 1, false, true, true));
        // A longer paragraph after a bare label: only when set small, with the table below.
        assert!(rest_of_caption("Table 1", long, 6, true, true, true));
        assert!(!rest_of_caption("Table 1", long, 6, false, true, true));
        assert!(!rest_of_caption("Table 1", long, 6, true, false, true));
        // A caption broken off mid-sentence, the rest set as a unit of its own.
        let rest = "three sites of the survey and the volume of each of them.";
        assert!(rest_of_caption("Table 2. Masses of the samples taken at the", rest, 2, true, false, true));
        assert!(!rest_of_caption("Table 2. Masses of the samples.", rest, 2, true, false, true));
        // Not running text of the other column of the page.
        assert!(!rest_of_caption("Table 2. Masses of the samples taken at the", rest, 2, true, false, false));
        assert!(!rest_of_caption("Table 1", long, 6, true, true, false));
        // Not the table's first row, even after a caption without a full stop.
        assert!(!rest_of_caption("Table 3 Major elements", "sample wt% SiO2 TiO2", 1, true, true, true));
    }

    #[test]
    fn a_listing_in_a_monospaced_font_is_no_table() {
        let line = |y: f32, cells: &[(f32, &str)], font: u16| {
            let chars: Vec<crate::rich::RichChar> = cells
                .iter()
                .flat_map(|&(x, t)| t.chars().enumerate().map(move |(k, c)| (x + 5.0 * k as f32, c)))
                .map(|(x, c)| {
                    let g = rc(c, x, x + 5.0);
                    crate::rich::RichChar { bbox: RectF { y0: y, y1: y + 10.0, ..g.bbox }, font, ..g }
                })
                .collect();
            RichLine { bbox: chars.iter().fold(chars[0].bbox, |r, c| r.union(&c.bbox)), vertical: false, dir: [1.0, 0.0], joined: false, chars }
        };
        let rows = [(10.0, "Site", "Depth"), (30.0, "Alpha", "12.5"), (50.0, "Beta", "8.1")];
        let page = RichPage {
            fonts: vec![
                crate::text::FontInfo::default(),
                crate::text::FontInfo { monospaced: true, ..Default::default() },
                // A Courier that the PDF does not flag as monospaced.
                crate::text::FontInfo { name: "CourierNewPSMT".into(), ..Default::default() },
            ],
            ..Default::default()
        };
        let region = RectF { x0: 0.0, y0: 0.0, x1: 300.0, y1: 200.0 };
        for (font, table) in [(0, true), (1, false), (2, false)] {
            let lines: Vec<RichLine> = rows.iter().map(|&(y, a, b)| line(y, &[(10.0, a), (100.0, b)], font)).collect();
            let refs: Vec<&RichLine> = lines.iter().collect();
            assert_eq!(crate::table::grid_rows(&page, &refs, region).is_some(), table, "font {font}");
        }
    }

    #[test]
    fn reference_starts() {
        assert!(refs::author_start("Almendros, J., Wilcock, W., Soule, D."));
        assert!(refs::author_start("Av´e Lallemant, H.G., Oldow, J.S., 2000."));
        assert!(refs::author_start("Arai, K., Matsuda, H."));
        assert!(!refs::author_start("Bru˜na, J.L."[..0].trim()));
        assert!(!refs::author_start("Geophysical investigation of rifting and volcanism"));
        assert!(!refs::author_start("In contrast, the northern part"));
    }

    #[test]
    fn bylines() {
        assert!(is_byline("Andrew F. Bell1*, Stephen Hernandez2, John McCloskey1, Mario Ruiz2, Peter C. LaFemina3"));
        assert!(is_byline("R. J. Brown · L. Civetta · I. Arienzo · M. D’Antonio"));
        assert!(is_byline("PETER CATTERMOLE"));
        assert!(is_byline("Eysteinn Tryggvason"));
        assert!(is_byline("Bowen Zhu 1,2,3and Zhigang Zeng 1,2,4,*"));
        assert!(is_byline("勝間田明男"));
        assert!(!is_byline("Monitoring and Modeling the Rapid Evolution of Earth’s Newest Volcanic Island: Hunga Tonga Hunga Ha’apai (Tonga) Using High Spatial Resolution Satellite Observations"));
        assert!(!is_strong_byline("Hydrothermal Calderas and Their Deposits"));
        assert!(is_strong_byline("J. B. Garvin, D. A. Slayback, V. Ferrini"));
        assert!(!is_byline("Key Points"));
        assert!(!is_byline("Geological Setting of the Izu Arc"));
    }

    #[test]
    fn letterspacing() {
        assert_eq!(collapse_letterspacing("G E O P H YS I C S Delayed submarine"), "GEOPHYSICS Delayed submarine");
        assert_eq!(collapse_letterspacing("Units A B and C"), "Units A B and C");
        assert_eq!(collapse_letterspacing("R E S U L T S"), "RESULTS");
    }

    #[test]
    fn continuation() {
        assert!(continues("the fracture network was", "formed in the magmatic state"));
        assert!(!continues("It ended.", "then"));
        assert!(continues("これは段落の途中で", "続く文章です。"));
        assert!(!continues("終わり。", "次"));
        // A stop after an abbreviation ends no sentence.
        assert!(continues("which may follow a cooling event, e.g.", "during a later stage"));
        assert!(continues("the same procedure as in Brown et al.", "(2015), which gives"));
        assert!(continues("as noted by A. B.", "and his students"));
        assert!(!continues("as shown by Brown et al.", "The next step"));
        assert!(!continues("deposited by unit F.", "Deposit G lies above"));
        // "Fig." goes on with its number only: a word after it is text out of order.
        assert!(continues("as the profile shows (Fig.", "3B), the slope"));
        assert!(!continues("the largest values (Fig.", "shows that the"));
        assert!(!ends_sentence("for comparison (cf."));
        assert!(ends_sentence("described by Brown et al."));
        assert!(ends_sentence("The answer was yes."));
        assert_eq!(abbreviation_end("as in (i. e."), Some(Abbrev::Word));
        assert_eq!(abbreviation_end("see Eqs."), Some(Abbrev::Number));
        assert_eq!(abbreviation_end("Brown et al."), Some(Abbrev::Name));
        assert_eq!(abbreviation_end("addressed to T.K."), Some(Abbrev::Name));
        assert_eq!(abbreviation_end("since the eruption."), None);
        assert_eq!(abbreviation_end("at 10 Ma."), None);
        assert_eq!(abbreviation_end("Report 3."), None);
    }

    /// A line of `t` from `x0`, top `y0`, 10 pt per character, in font `font`.
    fn line_at(t: &str, x0: f32, y0: f32, font: u16) -> RichLine {
        let mut x = x0;
        let chars: Vec<crate::rich::RichChar> = t
            .chars()
            .map(|c| {
                let mut ch = rc(c, x, x + 10.0);
                ch.bbox.y0 = y0;
                ch.bbox.y1 = y0 + 10.0;
                ch.font = font;
                x += 10.0;
                ch
            })
            .collect();
        RichLine { bbox: RectF { x0, y0, x1: x, y1: y0 + 10.0 }, vertical: false, dir: [1.0, 0.0], joined: false, chars }
    }

    fn unit_of(lines: Vec<RichLine>) -> Unit {
        let bbox = lines.iter().skip(1).fold(lines[0].bbox, |a, l| a.union(&l.bbox));
        Unit { kind: UnitKind::Text, bbox, lines, class: None, group: None, refs: refs::Ref::No }
    }

    #[test]
    fn japanese_section_numbers() {
        assert_eq!(heading_number("3・2 試料の採取"), Some(2));
        assert_eq!(heading_number("3・3\u{3000}試料の分析"), Some(2));
        assert_eq!(heading_number("3. 2\u{3000}観測の方法"), Some(2));
        assert_eq!(heading_number("3. 3 1990年以降の観測"), Some(2));
        assert_eq!(heading_number("2-1-3 試料"), Some(3));
        assert_eq!(heading_number("1・2年後に"), None);
        assert_eq!(heading_number("3. 2つの試料を比べる"), None);
        assert_eq!(heading_number("3. 2 samples were taken"), None);
        // The end of a sentence is no heading.
        assert!(japanese_sentence_end("この結果は今後さらに検討する必要がある．"));
        assert!(japanese_sentence_end("り組みはここで一段落した。"));
        assert!(!japanese_sentence_end("3．結論"));
        assert!(!japanese_sentence_end("Density of Samples ．"));
    }

    #[test]
    fn heading_at_the_end_of_a_block() {
        let font = |name: &str| FontInfo { name: name.into(), bold: false, italic: false, monospaced: false, serif: false };
        let fonts = [font("ABCDEF+Mincho"), font("Gothic"), font("GHIJKL+Mincho")];
        let body = 10.0;
        let block = |head_font: u16, prev: &str| {
            unit_of(vec![
                line_at("これは本文の最初の行であり次へ続く", 0.0, 0.0, 0),
                line_at(prev, 0.0, 12.0, 0),
                line_at("3・2 次の節", 0.0, 24.0, head_font),
            ])
        };
        // In another font after a full stop: a heading.
        assert_eq!(closing_heading_line(&block(1, "本文の続きで文が終わる．"), &fonts, body), Some(2));
        // In the body's font (another subset of it), or after an open sentence: text.
        assert_eq!(closing_heading_line(&block(2, "本文の続きで文が終わる．"), &fonts, body), None);
        assert_eq!(closing_heading_line(&block(1, "本文の続きで文は終わらず"), &fonts, body), None);
        // In the middle of the block, the paragraph after it in the body's font.
        let mut u = block(1, "本文の続きで文が終わる．");
        u.lines.push(line_at("次の節の本文がここから始まりさらに続く", 0.0, 36.0, 0));
        assert_eq!(closing_heading_line(&u, &fonts, body), Some(2));
        // After a bare list number (of a doubled text layer): no.
        let u = unit_of(vec![line_at("1.", 0.0, 0.0, 0), line_at("3.2 Next section", 0.0, 12.0, 1), line_at("The text of the section goes on here.", 0.0, 24.0, 0)]);
        assert_eq!(closing_heading_line(&u, &fonts, body), None);
    }

    #[test]
    fn japanese_heading_over_its_text() {
        let font = |name: &str| FontInfo { name: name.into(), bold: false, italic: false, monospaced: false, serif: false };
        let fonts = [font("Mincho"), font("Gothic"), font("Latin-Bold"), font("Latin")];
        // A heading in another font over its paragraph.
        let head = line_at("4）試料の分析", 0.0, 0.0, 1);
        assert!(japanese_head_over_text(&head, &line_at("本文がここから始まる。", 0.0, 12.0, 0), &fonts));
        // The rest of a letter-spaced heading on the same baseline, or a line that stops
        // on a particle: no.
        assert!(!japanese_head_over_text(&head, &line_at("法", 100.0, 0.0, 0), &fonts));
        assert!(!japanese_head_over_text(&line_at("１．試料の分析が", 0.0, 0.0, 1), &line_at("ある。", 0.0, 12.0, 0), &fonts));
        // Latin words in a bold font of their own, the Japanese in the text's font: by
        // its Japanese, the line is not apart.
        let latin = |mut l: RichLine, f: u16| {
            for c in l.chars.iter_mut().filter(|c| c.c.is_ascii_alphabetic()) {
                c.font = f;
            }
            l
        };
        let mixed = latin(line_at("１．試料（Samples of the study area）", 0.0, 0.0, 0), 2);
        let text = latin(line_at("を述べる。Samples were taken", 0.0, 12.0, 0), 3);
        assert!(!line_apart(&mixed, &text, &fonts));
        assert!(line_apart(&latin(line_at("１．試料（Samples）", 0.0, 0.0, 1), 2), &text, &fonts));
    }

    #[test]
    fn one_line_indent() {
        let para = unit_of(vec![line_at("The first line of a paragraph", 20.0, 0.0, 0), line_at("and the next line of it, which", 0.0, 12.0, 0), line_at("goes on to the end of it.", 0.0, 24.0, 0)]);
        let units = vec![para, unit_of(vec![line_at("A paragraph of one line, set in.", 20.0, 40.0, 0)]), unit_of(vec![line_at("The last line of a paragraph.", 0.0, 60.0, 0)])];
        assert!(first_line_indented(&units, 0, 10.0));
        assert!(first_line_indented(&units, 1, 10.0));
        assert!(!first_line_indented(&units, 2, 10.0));
        // A Japanese paragraph indented by an ideographic space (extracted as a space
        // whose glyph box starts at the edge): indented by its first ink.
        let ja = unit_of(vec![line_at(" 段落の最初の行である", 0.0, 0.0, 0), line_at("次の行が続く。", 0.0, 12.0, 0)]);
        assert!(first_line_indented(&[ja], 0, 10.0));
    }

    #[test]
    fn japanese_paragraphs_run_together() {
        // The second paragraph opens with an ideographic space at the left edge.
        let u = unit_of(vec![
            line_at("これは最初の段落の文で", 0.0, 0.0, 0),
            line_at("ある。", 0.0, 12.0, 0),
            line_at(" 次の段落はここから始", 0.0, 24.0, 0),
            line_at("まり、続く。", 0.0, 36.0, 0),
        ]);
        let parts = split_paragraphs(vec![u], 10.0);
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[1].lines.len(), 2);
        // Even after a sentence that filled its line.
        let u = unit_of(vec![
            line_at("これは最初の段落の文で", 0.0, 0.0, 0),
            line_at("あり、ここで終わった。", 0.0, 12.0, 0),
            line_at(" 次の段落はここから始", 0.0, 24.0, 0),
            line_at("まり、続く。", 0.0, 36.0, 0),
        ]);
        assert_eq!(split_paragraphs(vec![u], 10.0).len(), 2);
        // A line set in without a typed blank still needs the line before it to stop short
        // (a quotation or an equation set in from the edge).
        let u = unit_of(vec![
            line_at("これは最初の段落の文で", 0.0, 0.0, 0),
            line_at("あり、ここで終わった。", 0.0, 12.0, 0),
            line_at("次の段落はここから始", 10.0, 24.0, 0),
            line_at("まり、続く。", 0.0, 36.0, 0),
        ]);
        assert_eq!(split_paragraphs(vec![u], 10.0).len(), 1);
    }

    #[test]
    fn column_under_a_full_width_abstract() {
        let block = |x0: f32, y0: f32, n: usize, chars: usize| unit_of((0..n).map(|k| line_at(&"a".repeat(chars), x0, y0 + k as f32 * 12.0, 0)).collect());
        // An abstract over two columns, a paragraph and a last line in the left column,
        // running text in the right one.
        let units = vec![block(0.0, 0.0, 3, 50), block(0.0, 50.0, 4, 24), block(0.0, 100.0, 1, 23), block(260.0, 50.0, 6, 24)];
        assert_eq!(column_width(&units, 2), Some(240.0));
        // Without the right column, the abstract is the widest block over the line.
        assert_eq!(column_width(&units[..3], 2), Some(500.0));
        // A piece beside the line within its column (a formula's other part) does not
        // turn the column's paragraph into a block over two columns.
        let units = vec![block(0.0, 0.0, 4, 24), block(0.0, 60.0, 1, 5), block(100.0, 55.0, 2, 5)];
        assert_eq!(column_width(&units, 1), Some(240.0));
        // A block that starts well inside the line (a legend in a figure over its
        // caption) is not the line's column.
        assert_eq!(column_width(&[block(50.0, 0.0, 4, 14), block(0.0, 60.0, 1, 12)], 1), None);
        // Nor is a block set in like the line elsewhere in the column, when the block
        // right above the line starts at the edge (the source under a quotation).
        let units = vec![block(0.0, 0.0, 4, 24), block(40.0, 60.0, 3, 18), block(0.0, 100.0, 4, 24), block(40.0, 150.0, 1, 18)];
        assert_eq!(column_width(&units, 3), None);
        // No running text over or under the line: nothing to measure it against.
        assert_eq!(column_width(&[block(0.0, 0.0, 1, 10)], 0), None);
    }

    #[test]
    fn formula_latex_rejected() {
        assert_eq!(tidy_latex("a=b\\quad\\quad\\, c").as_deref(), Some("a=b\\quad c"));
        assert_eq!(tidy_latex(&format!("{}a=b{}c", "~".repeat(40), "~".repeat(60))).as_deref(), Some("~a=b~c"));
        assert_eq!(tidy_latex("\\newcommand{\\de}{\\delta}x=\\de"), None);
        assert_eq!(tidy_latex("x_{\\mathrm{~\\dot{~}\\dot{~}\\dot{~}2}}"), None);
        assert_eq!(tidy_latex("\\mathrm{Re}=\\rho uD/\\eta").as_deref(), Some("\\mathrm{Re}=\\rho uD/\\eta"));
    }

    #[test]
    fn japanese_in_formula_text() {
        let wide = RectF { x0: 0.0, y0: 0.0, x1: 120.0, y1: 20.0 };
        let tall = RectF { x0: 0.0, y0: 0.0, x1: 9.0, y1: 40.0 };
        assert!(japanese_formula_text("［位 置］32°53′N, 131°0′E", wide));
        assert!(japanese_formula_text("ヨ邸 ζ Q", wide));
        // One kana or kanji at a time in a column of vertical writing.
        assert!(japanese_formula_text("く ‘ ←", tall));
        assert!(japanese_formula_text("O幽α", tall));
        // OCR's kanji for math signs, the middle dot for a product, stray kanji in a formula.
        assert!(!japanese_formula_text("x 二 a 一 b", wide));
        assert!(!japanese_formula_text("a・b ＝ c", wide));
        assert!(!japanese_formula_text("[Ol/(Ol+Qz+Pl)] 匸 x", wide));
        assert!(!japanese_formula_text("÷禽v 砿", wide));
        assert!(!japanese_formula_text("휕M 휕t + 휕 휕x", tall));
    }

    #[test]
    fn prose_inside_a_formula_box() {
        let font = |name: &str| FontInfo { name: name.into(), bold: false, italic: false, monospaced: false, serif: true };
        let line = |s: &str, x: f32, y: f32, size: f32, font: u16| {
            let chars: Vec<_> = s.chars().enumerate().map(|(i, c)| crate::rich::RichChar { bbox: RectF { x0: x + i as f32 * 5.0, y0: y, x1: x + i as f32 * 5.0 + 5.0, y1: y + size }, size, font, ..rc(c, 0.0, 0.0) }).collect();
            RichLine { bbox: RectF { x0: x, y0: y, x1: x + s.chars().count() as f32 * 5.0, y1: y + size }, vertical: false, dir: [1.0, 0.0], joined: false, chars }
        };
        // A formula in two pieces far apart: its box takes in two lines of prose.
        let top = line("a+b", 100.0, 0.0, 10.0, 1);
        let bottom = line("c=d", 100.0, 60.0, 10.0, 1);
        let unit = Unit { kind: UnitKind::Text, bbox: RectF { x0: 100.0, y0: 0.0, x1: 160.0, y1: 70.0 }, lines: vec![top.clone(), bottom.clone()], class: None, group: None, refs: refs::Ref::No };
        let prose = [line("we compared the results of the", 40.0, 20.0, 10.0, 0), line("models with the data", 40.0, 40.0, 10.0, 0)];
        let page = |extra: Vec<RichLine>| RichPage {
            width: 600.0,
            height: 800.0,
            blocks: vec![RichBlock::Text { bbox: unit.bbox, lines: [vec![top.clone(), bottom.clone()], extra].concat() }],
            fonts: vec![font("Times-Roman"), font("CMMI10")],
            outlined: false,
        };
        assert!(prose_in_box(&unit, &page(prose.to_vec())) >= 3);
        // Nothing but the formula's own lines.
        assert_eq!(prose_in_box(&unit, &page(Vec::new())), 0);
        // Subscripts set apart in a smaller size, and letters in a math font, are no prose.
        let subs = vec![line("core", 105.0, 8.0, 6.0, 0), line("surf", 125.0, 8.0, 6.0, 0), line("cond", 145.0, 8.0, 6.0, 0), line("max", 105.0, 30.0, 10.0, 1)];
        assert_eq!(prose_in_box(&unit, &page(subs)), 0);
    }

    #[test]
    fn direction_of_a_page() {
        // A line of `n` copies of `c`: vertical, horizontal or turned by 90 degrees.
        let line = |c: char, n: usize, vertical: bool, dir: [f32; 2]| {
            let chars: Vec<_> = (0..n).map(|i| crate::rich::RichChar { c: if i % 5 == 4 { ' ' } else { c }, ..rc(c, i as f32 * 10.0, i as f32 * 10.0 + 10.0) }).collect();
            RichLine { bbox: RectF { x0: 0.0, y0: 0.0, x1: 10.0, y1: n as f32 * 10.0 }, vertical, dir, joined: false, chars }
        };
        let page = |lines: Vec<RichLine>| RichPage {
            width: 400.0,
            height: 600.0,
            blocks: vec![RichBlock::Text { bbox: RectF { x0: 0.0, y0: 0.0, x1: 400.0, y1: 600.0 }, lines }],
            fonts: Vec::new(),
            outlined: false,
        };
        let col = |n| line('あ', n, true, [0.0, 1.0]);
        let row = |c, n| line(c, n, false, [1.0, 0.0]);
        // A vertical page with a horizontal page number and running head: vertical.
        assert!(page_direction(&page(vec![col(500), row('5', 3), row('章', 12)]), true));
        // A horizontal page (contents, a colophon) with a vertical running head down its side.
        assert!(!page_direction(&page(vec![row('目', 300), col(15)]), true));
        // Mixed: vertical columns beside a horizontal box of half as much text.
        assert!(page_direction(&page(vec![col(200), row('文', 400)]), true));
        // A short horizontal label alone keeps the book's direction.
        assert!(page_direction(&page(vec![row('図', 30)]), true));
        // A vertical page in a horizontal document, and a horizontal one there.
        assert!(page_direction(&page(vec![col(500), row('1', 4)]), false));
        assert!(!page_direction(&page(vec![row('a', 800), col(300)]), false));
        // Turned Latin letters taken for vertical lines are no vertical writing.
        assert!(!page_direction(&page(vec![line('x', 300, true, [0.0, 1.0]), row('a', 20)]), false));
        // Turned lines count for neither direction.
        assert!(page_direction(&page(vec![col(100), line('a', 600, false, [0.0, -1.0])]), true));
    }

    #[test]
    fn pages_set_the_other_way() {
        // A page of `n` characters of type size `size`.
        let page = |no: u32, n: usize, size: f32| {
            let chars = (0..n).map(|i| crate::rich::RichChar { size, ..rc('a', i as f32, i as f32 + 1.0) }).collect();
            let line = RichLine { bbox: RectF { x0: 0.0, y0: 0.0, x1: n as f32, y1: 10.0 }, vertical: false, dir: [1.0, 0.0], joined: false, chars };
            let rich = RichPage {
                width: 400.0,
                height: 600.0,
                blocks: vec![RichBlock::Text { bbox: line.bbox, lines: vec![line] }],
                fonts: Vec::new(),
                outlined: false,
            };
            PageData { page: no, rich, links: Vec::new(), dl: None, ocr: false, scan: false, layout: Vec::new() }
        };
        // A vertical book in 10 pt with two horizontal pages in 8 pt.
        let pages = vec![page(0, 900, 10.0), page(1, 200, 8.0), page(2, 900, 10.0), page(3, 200, 8.0)];
        let dirs = [true, false, true, false];
        assert_eq!(body_size(&pages), 10.0);
        assert_eq!(turned_body_size(&pages, &dirs, true, 10.0), 8.0);
        // Too little text on them to tell: the document's.
        assert_eq!(turned_body_size(&pages[..2], &dirs[..2], true, 10.0), 10.0);
        // A node on a page of the other direction, by its anchor; without an anchor, none.
        let anchors = [(0, 0.0), (1, 0.0), (2, 0.0)];
        assert!(!node_turned(&anchors, &dirs, 0, true));
        assert!(node_turned(&anchors, &dirs, 1, true));
        assert!(node_turned(&anchors, &dirs, 2, false));
        assert!(!node_turned(&anchors, &dirs, 5, true));
    }
}
