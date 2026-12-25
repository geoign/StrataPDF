//! OCR glue: run an engine over pages, keep the results per document (memory
//! plus an append-only disk cache), and expose them as text for selection,
//! search and reflow wherever the PDF's own text layer is unusable.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crossbeam_channel::{Receiver, unbounded};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
pub use strata_ocr::{Device, OcrEngine, models};

use crate::doc::{Document, Engine, open_engine};
use crate::geom::{QuadF, RectF};
use crate::render::render_page_rgb;
use crate::rich::{RichBlock, RichChar, RichLine, RichPage, reflow_flags};
use crate::text::{Block, PageText, TextChar, TextLine};

/// Resolution pages are rendered at for OCR (the NDLOCR-Lite default).
pub const OCR_DPI: f32 = 150.0;

/// Key of StrataPDF's entry in the `/PieceInfo` of a page whose OCR text was written
/// into the file. Its `/Private` stream holds the page's OCR record (a [`PageOcr`] as
/// JSON), so the file carries its OCR to the next opening, wherever it is moved.
pub const PIECE_KEY: &str = "StrataPDF";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OcrTextLine {
    /// Page space, points.
    pub bbox: RectF,
    pub text: String,
    /// Set vertically (Japanese), as the line reads upright; see `turn`.
    pub vertical: bool,
    pub block: Option<u32>,
    /// The engine's class of the line ("Main", "Title", "Caption", "Note",
    /// "InlineNote", "Advert"); absent in older caches.
    #[serde(default)]
    pub kind: Option<String>,
    /// How the line is turned on the page, in degrees clockwise from upright (a page
    /// read turned, `strata_ocr::OcrLine::turn`): a horizontal line runs down the page
    /// at 90, is upside down at 180 and runs up at 270.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub turn: u16,
}

fn is_zero(v: &u16) -> bool {
    *v == 0
}

impl OcrTextLine {
    /// The way the text runs on the page: a unit step along x or y (y down).
    fn advance(&self) -> (f32, f32) {
        match (self.vertical, self.turn) {
            (false, 90) | (true, 0) => (0.0, 1.0),
            (false, 180) | (true, 90) => (-1.0, 0.0),
            (false, 270) | (true, 180) => (0.0, -1.0),
            (true, 270) => (1.0, 0.0),
            (true, _) => (0.0, 1.0),
            (false, _) => (1.0, 0.0),
        }
    }

    /// The thickness of the line's box across its text: the size of its type.
    fn thickness(&self) -> f32 {
        if self.advance().0 != 0.0 { self.bbox.height() } else { self.bbox.width() }
    }

    /// The box turned back with its text, as it lies on the page set upright (turned
    /// about the origin, not moved back onto the page: for comparing the lines of one
    /// block).
    fn upright(&self) -> RectF {
        let b = self.bbox;
        match self.turn {
            90 => RectF { x0: b.y0, y0: -b.x1, x1: b.y1, y1: -b.x0 },
            180 => RectF { x0: -b.x1, y0: -b.y1, x1: -b.x0, y1: -b.y0 },
            270 => RectF { x0: -b.y1, y0: b.x0, x1: -b.y0, y1: b.x1 },
            _ => b,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OcrRegionInfo {
    pub bbox: RectF,
    pub kind: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PageOcr {
    pub page: u32,
    /// OCR was requested for this page although it has a text layer: prefer
    /// the OCR text over the existing one.
    #[serde(default)]
    pub forced: bool,
    pub engine: String,
    pub vertical: bool,
    pub lines: Vec<OcrTextLine>,
    pub regions: Vec<OcrRegionInfo>,
}

/// The characters of an OCR line with the comma and full stop of Japanese text as
/// printed: the engine reads "，" and "．" as "," and "." (not after a Latin
/// letter or a digit: "Fig.1", "3.5", "1.はじめに").
fn japanese_stops(t: &str) -> Vec<char> {
    let c: Vec<char> = t.chars().collect();
    let cjk = |x: char| matches!(x as u32, 0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0xFF01..=0xFF60);
    (0..c.len())
        .map(|i| {
            let before = i.checked_sub(1).map(|k| c[k]);
            let after = c.get(i + 1).copied();
            let japanese = before.is_some_and(cjk) || (after.is_some_and(cjk) && !before.is_some_and(|b| b.is_ascii_alphanumeric()));
            match c[i] {
                ',' if japanese => '，',
                '.' if japanese => '．',
                x => x,
            }
        })
        .collect()
}

/// Evenly spaced character boxes along an OCR line (the engines report lines only),
/// in the order the text runs.
fn char_boxes(l: &OcrTextLine) -> Vec<(char, RectF)> {
    let chars: Vec<char> = l.text.chars().collect();
    let n = chars.len().max(1) as f32;
    let b = l.bbox;
    let (ax, ay) = l.advance();
    chars
        .into_iter()
        .enumerate()
        .map(|(i, c)| {
            let (i0, i1) = (i as f32 / n, (i + 1) as f32 / n);
            let r = if ay > 0.0 {
                RectF { x0: b.x0, x1: b.x1, y0: b.y0 + b.height() * i0, y1: b.y0 + b.height() * i1 }
            } else if ay < 0.0 {
                RectF { x0: b.x0, x1: b.x1, y0: b.y1 - b.height() * i1, y1: b.y1 - b.height() * i0 }
            } else if ax < 0.0 {
                RectF { x0: b.x1 - b.width() * i1, x1: b.x1 - b.width() * i0, y0: b.y0, y1: b.y1 }
            } else {
                RectF { x0: b.x0 + b.width() * i0, x1: b.x0 + b.width() * i1, y0: b.y0, y1: b.y1 }
            };
            (c, r)
        })
        .collect()
}

fn quad(r: RectF) -> QuadF {
    QuadF { ul: [r.x0, r.y0], ur: [r.x1, r.y0], ll: [r.x0, r.y1], lr: [r.x1, r.y1] }
}

impl PageOcr {
    /// Whether the OCR found any text on the page.
    pub fn has_text(&self) -> bool {
        self.lines.iter().any(|l| !l.text.trim().is_empty())
    }

    /// Lines of running text: not those the engine read inside a figure, chart or table
    /// (labels, cells), which the reflow leaves to the figure's image. Search, selection
    /// and the searchable PDF take every line.
    fn running(&self) -> impl Iterator<Item = &OcrTextLine> {
        self.lines.iter().filter(|l| l.kind.as_deref() != Some("InFigure"))
    }

    fn blocks(&self, figures: bool) -> Vec<Vec<&OcrTextLine>> {
        let mut out: Vec<Vec<&OcrTextLine>> = Vec::new();
        let mut last_block: Option<Option<u32>> = None;
        let lines: Box<dyn Iterator<Item = &OcrTextLine>> = if figures { Box::new(self.lines.iter()) } else { Box::new(self.running()) };
        for l in lines {
            match (last_block, l.block) {
                (Some(Some(a)), Some(b)) if a == b => out.last_mut().unwrap().push(l),
                _ => out.push(vec![l]),
            }
            last_block = Some(l.block);
        }
        out
    }

    /// Text for selection and copy in the viewer.
    pub fn to_page_text(&self) -> PageText {
        let blocks = self
            .paragraphs(false, true)
            .into_iter()
            .map(|ls| {
                let lines: Vec<TextLine> = ls
                    .iter()
                    .map(|l| {
                        let size = l.thickness() * 0.85;
                        TextLine {
                            bbox: l.bbox,
                            vertical: l.vertical && l.turn == 0,
                            chars: char_boxes(l)
                                .into_iter()
                                .map(|(c, r)| TextChar { c, quad: quad(r), origin: [r.x0, r.y1], size, font: u16::MAX, argb: 0xff000000 })
                                .collect(),
                        }
                    })
                    .collect();
                let bbox = lines.iter().skip(1).fold(lines[0].bbox, |a, l| a.union(&l.bbox));
                Block::Text { bbox, lines }
            })
            .collect();
        PageText { blocks, fonts: Vec::new() }
    }

    /// Split OCR text blocks the way the reflow heuristics expect: vertical
    /// text one column per block (paragraphs are found from indents later),
    /// horizontal text at indented lines and after short lines.
    fn paragraph_blocks(&self) -> Vec<Vec<&OcrTextLine>> {
        self.paragraphs(true, false)
    }

    /// Paragraphs from indents and short lines. With `split_columns`, vertical
    /// text is returned one column per group (the reflow heuristics rejoin
    /// columns themselves); otherwise columns are grouped into paragraphs. With
    /// `figures`, the text read inside figures and tables too.
    fn paragraphs(&self, split_columns: bool, figures: bool) -> Vec<Vec<&OcrTextLine>> {
        let mut out = Vec::new();
        for ls in self.blocks(figures) {
            let vertical = ls.iter().all(|l| l.vertical);
            if vertical && split_columns && ls.iter().all(|l| l.turn == 0) {
                out.extend(ls.into_iter().map(|l| vec![l]));
                continue;
            }
            // (Lines compared as they lie on the page set upright: a page read turned.)
            let bb = ls.iter().skip(1).fold(ls[0].upright(), |a, l| a.union(&l.upright()));
            let mut cur: Vec<&OcrTextLine> = Vec::new();
            for l in ls {
                // (A wide gap parts paragraphs too: the engine's block can hold a
                // journal's masthead and an abstract far below it.)
                let u = l.upright();
                let (indented, prev_short, gap) = if vertical {
                    let size = u.width().max(1.0);
                    (u.y0 - bb.y0 > size * 0.6, cur.last().is_some_and(|p| p.upright().y1 < bb.y1 - size * 1.5), cur.last().is_some_and(|p| p.upright().x0 - u.x1 > size * 1.5))
                } else {
                    let size = u.height().max(1.0);
                    (u.x0 - bb.x0 > size * 0.7, cur.last().is_some_and(|p| p.upright().x1 < bb.x1 - size * 1.5), cur.last().is_some_and(|p| u.y0 - p.upright().y1 > size * 1.5))
                };
                if !cur.is_empty() && (indented || prev_short || gap) {
                    out.push(std::mem::take(&mut cur));
                }
                cur.push(l);
            }
            if !cur.is_empty() {
                out.push(cur);
            }
        }
        out
    }

    /// Structured text for reflow, with figure/table regions as image blocks.
    /// The engine's layout of the page in the classes of the layout model: (line
    /// box, class, region) per line of running text, as reflow takes them from that model for pages
    /// with a text layer. Titles become section headers, captions and notes stay
    /// what they are, and lines inside a running head or page number region are
    /// page headers. Empty for OCR results cached without line classes.
    pub fn layout_classes(&self) -> Vec<(RectF, usize, usize)> {
        use strata_ocr::layout::{CAPTION, FOOTNOTE, PAGE_FOOTER, PAGE_HEADER, SECTION_HEADER, TEXT};
        if self.lines.iter().all(|l| l.kind.is_none()) {
            return Vec::new();
        }
        let region_of = |b: &RectF| {
            let (x, y) = ((b.x0 + b.x1) / 2.0, (b.y0 + b.y1) / 2.0);
            self.regions.iter().find(|r| matches!(r.kind.as_str(), "Header" | "Folio") && r.bbox.x0 <= x && x <= r.bbox.x1 && r.bbox.y0 <= y && y <= r.bbox.y1).map(|r| r.kind.as_str())
        };
        self.running()
            .enumerate()
            .map(|(i, l)| {
                let class = match (region_of(&l.bbox), l.kind.as_deref()) {
                    (Some("Header"), _) => PAGE_HEADER,
                    (Some(_), _) => PAGE_FOOTER,
                    (None, Some("Title")) => SECTION_HEADER,
                    (None, Some("Caption")) => CAPTION,
                    (None, Some("Note")) => FOOTNOTE,
                    _ => TEXT,
                };
                // (Lines of one text block are one region; others each their own.)
                (l.bbox, class, l.block.map_or(10_000 + i, |b| b as usize))
            })
            .collect()
    }

    /// Type size of each line, from the thickness of its box. A box is as thick as
    /// the ink of its line: a line without ascenders or descenders, or of kana, or a
    /// short one comes out smaller than its neighbours of the same size. Lines of one
    /// text block share a size (the median), unless one stands well apart; headings
    /// keep their own. Latin boxes run taller than Japanese ones of the same size.
    fn line_sizes(&self) -> HashMap<*const OcrTextLine, f32> {
        let raw = |l: &OcrTextLine| {
            let latin = {
                let (mut ascii, mut all) = (0usize, 0usize);
                for c in l.text.chars().filter(|c| !c.is_whitespace()) {
                    all += 1;
                    ascii += c.is_ascii() as usize;
                }
                !l.vertical && all >= 4 && ascii * 10 >= all * 7
            };
            l.thickness() * if latin { 0.78 } else { 0.85 }
        };
        let mut out: HashMap<*const OcrTextLine, f32> = self.lines.iter().map(|l| (l as *const _, raw(l))).collect();
        // (Headings apart from the running text of their block: two lines of one
        // heading share a size.)
        let mut by_block: HashMap<(u32, bool), Vec<&OcrTextLine>> = HashMap::new();
        for l in &self.lines {
            if let Some(b) = l.block {
                by_block.entry((b, l.kind.as_deref() == Some("Title"))).or_default().push(l);
            }
        }
        for ls in by_block.values().filter(|ls| ls.len() >= 2) {
            let mut v: Vec<f32> = ls.iter().map(|l| raw(l)).collect();
            v.sort_by(f32::total_cmp);
            let med = v[v.len() / 2];
            for l in ls {
                let r = raw(l);
                if r >= med * 0.7 && r <= med * 1.35 {
                    out.insert(*l as *const _, med);
                }
            }
        }
        out
    }

    pub fn to_rich(&self, width: f32, height: f32) -> RichPage {
        let sizes = self.line_sizes();
        let mut blocks: Vec<RichBlock> = self
            .paragraph_blocks()
            .into_iter()
            .map(|ls| {
                let n = ls.len();
                let lines: Vec<RichLine> = ls
                    .iter()
                    .enumerate()
                    .map(|(i, l)| {
                        let size = sizes.get(&(*l as *const OcrTextLine)).copied().unwrap_or(l.thickness() * 0.85);
                        // Hyphenated line break in Latin text: join like MuPDF's dehyphenation.
                        let next_lower = ls.get(i + 1).and_then(|n| n.text.chars().next()).is_some_and(|c| c.is_lowercase());
                        let joined = i + 1 < n && l.text.ends_with('-') && next_lower;
                        // (A turned line is turned text to the reflow, as in a text layer.)
                        let (dx, dy) = l.advance();
                        RichLine {
                            bbox: l.bbox,
                            vertical: l.vertical && l.turn == 0,
                            dir: [dx, dy],
                            joined,
                            chars: char_boxes(l).into_iter().zip(japanese_stops(&l.text)).map(|((_, bbox), c)| RichChar { c, bbox, origin: [bbox.x0, bbox.y1], size, font: u16::MAX, bold: false, argb: 0xff000000 }).collect(),
                        }
                    })
                    .collect();
                let bbox = lines.iter().skip(1).fold(lines[0].bbox, |a, l| a.union(&l.bbox));
                RichBlock::Text { bbox, lines }
            })
            .collect();
        for r in &self.regions {
            if matches!(r.kind.as_str(), "Figure" | "Chart" | "Table") {
                blocks.push(RichBlock::Image { bbox: r.bbox });
            }
        }
        RichPage { width, height, blocks, fonts: Vec::new(), outlined: false }
    }

    /// Case-insensitive search in OCR text; one quad per matched line segment.
    pub fn search(&self, needle: &str) -> Vec<QuadF> {
        let needle: Vec<char> = needle.chars().flat_map(char::to_lowercase).filter(|c| !c.is_whitespace()).collect();
        if needle.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for l in &self.lines {
            let boxes = char_boxes(l);
            let hay: Vec<(char, RectF)> = boxes.iter().filter(|(c, _)| !c.is_whitespace()).map(|(c, r)| (c.to_lowercase().next().unwrap_or(*c), *r)).collect();
            if hay.len() < needle.len() {
                continue;
            }
            for i in 0..=hay.len() - needle.len() {
                if hay[i..i + needle.len()].iter().zip(&needle).all(|(a, b)| a.0 == *b) {
                    let r = hay[i..i + needle.len()].iter().skip(1).fold(hay[i].1, |a, (_, r)| a.union(r));
                    out.push(quad(r));
                }
            }
        }
        out
    }
}

/// Per-document OCR results with a JSON-lines disk cache keyed by file identity.
pub struct OcrStore {
    pages: RwLock<HashMap<u32, Arc<PageOcr>>>,
    cache_file: Option<PathBuf>,
    revision: AtomicU64,
}

fn cache_dir() -> Option<PathBuf> {
    directories::ProjectDirs::from("", "", "StrataPDF").map(|d| d.data_local_dir().join("ocr"))
}

/// Per-file cache key: path, size and modification time.
pub fn cache_key(path: &Path) -> Option<String> {
    use std::hash::{Hash, Hasher};
    // The same file opened by a relative path must hit the same entry.
    // (`canonicalize` returns a verbatim `\\?\` path on Windows; drop the prefix.)
    let canon = std::fs::canonicalize(path).map(|p| {
        let s = p.to_string_lossy().into_owned();
        PathBuf::from(s.strip_prefix(r"\\?\").unwrap_or(&s))
    });
    let path = &canon.unwrap_or_else(|_| path.to_path_buf());
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    let mut h = std::collections::hash_map::DefaultHasher::new();
    path.to_string_lossy().to_lowercase().hash(&mut h);
    meta.len().hash(&mut h);
    mtime.hash(&mut h);
    Some(format!("{:016x}", h.finish()))
}

impl OcrStore {
    pub fn open(path: &Path) -> OcrStore {
        let cache_file = cache_dir().zip(cache_key(path)).map(|(d, k)| d.join(format!("{k}.jsonl")));
        let mut pages = HashMap::new();
        if let Some(f) = &cache_file
            && let Ok(s) = std::fs::read_to_string(f)
        {
            for line in s.lines() {
                if let Ok(p) = serde_json::from_str::<PageOcr>(line) {
                    pages.insert(p.page, Arc::new(p));
                }
            }
        }
        OcrStore { pages: RwLock::new(pages), cache_file, revision: AtomicU64::new(0) }
    }

    /// A store without a disk cache, holding the OCR records written into the file
    /// (`write_searchable`): for OCR whose result goes into the file itself.
    pub fn embedded(path: &Path, password: Option<&str>) -> OcrStore {
        let store = OcrStore { pages: RwLock::new(HashMap::new()), cache_file: None, revision: AtomicU64::new(0) };
        if let Ok((Engine::Pdf(pdf), _)) = open_engine(path, password) {
            store.load_embedded(&pdf);
        }
        store
    }

    /// Take in the OCR records written into the pages of a PDF (`save_searchable_pdf`).
    /// A record fills a page the cache lacks, and replaces a cached page it reads better
    /// than ([`strata_ocr::engine_rank`]). Not written to the cache: the file itself keeps
    /// them.
    pub(crate) fn load_embedded(&self, pdf: &mupdf::pdf::PdfDocument) {
        let n = pdf.page_count().unwrap_or(0).max(0);
        let mut pages = self.pages.write();
        for p in 0..n {
            let Some(rec) = read_record(pdf, p) else { continue };
            let replace = match pages.get(&(p as u32)) {
                None => true,
                Some(c) => strata_ocr::engine_rank(&rec.engine) > strata_ocr::engine_rank(&c.engine),
            };
            if replace {
                pages.insert(p as u32, Arc::new(rec));
            }
        }
    }

    pub fn get(&self, page: u32) -> Option<Arc<PageOcr>> {
        self.pages.read().get(&page).cloned()
    }

    pub fn len(&self) -> usize {
        self.pages.read().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Pages `engine` would read again: read by an older version, or by an engine that
    /// reads less well ([`strata_ocr::rereads`]).
    pub fn outdated(&self, engine: &str) -> usize {
        self.pages.read().values().filter(|p| strata_ocr::rereads(engine, &p.engine)).count()
    }

    /// Bumped whenever a page is added.
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    fn insert(&self, p: PageOcr) {
        if let Some(f) = &self.cache_file
            && let Some(dir) = f.parent()
            && std::fs::create_dir_all(dir).is_ok()
            && let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(f)
            && let Ok(line) = serde_json::to_string(&p)
        {
            let _ = writeln!(file, "{line}");
        }
        self.pages.write().insert(p.page, Arc::new(p));
        self.revision.fetch_add(1, Ordering::AcqRel);
    }
}

/// OCR one page of an open engine.
pub(crate) fn ocr_page(eng: &Engine, page: u32, ocr: &dyn OcrEngine, dpi: f32) -> Result<PageOcr, String> {
    let dl = eng.load_page(page as i32).and_then(|p| p.to_display_list(false)).map_err(|e| e.to_string())?;
    let b = dl.bounds();
    let scale = dpi / 72.0;
    let (w, h, rgb) = render_page_rgb(&dl, scale, false)?;
    let img = image::RgbImage::from_raw(w, h, rgb).ok_or("bad image buffer")?;
    // The page at twice the resolution, for lines of Latin text.
    let detail = render_page_rgb(&dl, scale * 2.0, false).ok().and_then(|(w, h, rgb)| image::RgbImage::from_raw(w, h, rgb));
    let res = ocr.recognize_detailed(&img, detail.as_ref()).map_err(|e| e.to_string())?;
    let to_pt = |r: [f32; 4]| RectF { x0: r[0] / scale + b.x0, y0: r[1] / scale + b.y0, x1: r[2] / scale + b.x0, y1: r[3] / scale + b.y0 };
    Ok(PageOcr {
        page,
        forced: false,
        engine: ocr.name().to_string(),
        vertical: res.vertical,
        lines: res.lines.into_iter().map(|l| OcrTextLine { bbox: to_pt(l.bbox), text: l.text, vertical: l.vertical, block: l.block.map(|b| b as u32), kind: Some(format!("{:?}", l.kind)), turn: l.turn }).collect(),
        regions: res.regions.into_iter().map(|r| OcrRegionInfo { bbox: to_pt(r.bbox), kind: format!("{:?}", r.kind) }).collect(),
    })
}

fn has_embedded_ocr(eng: &Engine, page: u32) -> bool {
    matches!(eng, Engine::Pdf(pdf) if pdf.find_page(page as i32).is_ok_and(|p| crate::textlayer::has_record(&p)))
}

/// Whether OCR of `scope` covers a page, and if so whether its text is to replace the
/// page's own text layer.
fn ocr_wanted(eng: &Engine, page: u32, scope: OcrScope) -> Option<bool> {
    let forced = scope == OcrScope::All;
    let Ok(pg) = eng.load_page(page as i32) else { return None };
    let Ok(b) = pg.bounds() else { return None };
    let Ok(tp) = pg.to_text_page(reflow_flags()) else { return Some(forced) };
    let rich = RichPage::from_page(&pg, &tp, b.width(), b.height());
    if crate::reflow::needs_ocr(&rich).is_some() {
        return Some(forced);
    }
    let scan = crate::reflow::scanned_with_text(&rich);
    match scope {
        OcrScope::All => Some(true),
        // A scan whose text layer is mostly garbage (text view shows the page image).
        OcrScope::Needed => (scan && crate::reflow::ocr_layer_quality(&rich) < 0.4).then_some(true),
        OcrScope::Scans => scan.then_some(true),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OcrScope {
    /// Pages without a usable text layer.
    Needed,
    /// Scanned pages, also those with another program's OCR text, which ours replaces.
    Scans,
    /// Every page; the OCR text replaces the page's own.
    All,
}

#[derive(Clone, Debug)]
pub enum OcrEvent {
    Progress { done: usize, total: usize },
    Page(u32),
    Done { pages: usize },
    Error(String),
}

/// OCR the pages of `scope` that `store` has not read with this engine (pages read by
/// older models or by a less accurate engine are read again), reporting through `on`; `Done`
/// is not sent when cancelled. Returns the pages read. Blocking.
pub fn ocr_document(
    path: &Path,
    password: Option<&str>,
    scope: OcrScope,
    engine: &dyn OcrEngine,
    store: &OcrStore,
    cancel: &AtomicBool,
    on: &mut dyn FnMut(OcrEvent),
) -> Result<Vec<u32>, String> {
    let (eng, _) = open_engine(path, password).map_err(|e| e.to_string())?;
    let n = eng.page_count().map_err(|e| e.to_string())?.max(0) as u32;
    let pages: Vec<(u32, bool)> = (0..n)
        .filter_map(|p| {
            if let Some(old) = store.get(p) {
                if !strata_ocr::rereads(engine.name(), &old.engine) {
                    return None;
                }
                // Our own text layer can make the page look born digital. A new
                // reading must replace that layer, even in the default scope.
                if has_embedded_ocr(&eng, p) {
                    return Some((p, true));
                }
            }
            ocr_wanted(&eng, p, scope).map(|forced| (p, forced))
        })
        .collect();
    let total = pages.len();
    on(OcrEvent::Progress { done: 0, total });
    let mut read = Vec::with_capacity(total);
    for (i, &(p, forced)) in pages.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Ok(read);
        }
        match ocr_page(&eng, p, engine, OCR_DPI) {
            Ok(mut r) => {
                r.forced = forced;
                store.insert(r);
                read.push(p);
                on(OcrEvent::Page(p));
            }
            Err(e) => on(OcrEvent::Error(format!("{} ページ: {e}", p + 1))),
        }
        on(OcrEvent::Progress { done: i + 1, total });
    }
    on(OcrEvent::Done { pages: read.len() });
    Ok(read)
}

impl Document {
    /// OCR pages on a background thread ([`ocr_document`]).
    pub fn run_ocr(&self, scope: OcrScope, engine: Arc<dyn OcrEngine>, cancel: Arc<AtomicBool>) -> Receiver<OcrEvent> {
        let (tx, rx) = unbounded();
        let path = self.info().path.clone();
        let password = self.password();
        let waker = self.waker();
        let store = self.ocr_store().clone();
        std::thread::Builder::new()
            .name("strata-ocr".into())
            .spawn(move || {
                let mut on = |ev: OcrEvent| {
                    let _ = tx.send(ev);
                    waker();
                };
                if let Err(e) = ocr_document(&path, password.as_deref(), scope, engine.as_ref(), &store, &cancel, &mut on) {
                    on(OcrEvent::Error(e));
                }
            })
            .ok();
        rx
    }
}

// ------------------------------------------------------------ searchable PDF

fn apply_vec(m: &mupdf::Matrix, x: f32, y: f32) -> (f32, f32) {
    (x * m.a + y * m.c, x * m.b + y * m.d)
}

fn apply_pt(m: &mupdf::Matrix, x: f32, y: f32) -> (f32, f32) {
    let (vx, vy) = apply_vec(m, x, y);
    (vx + m.e, vy + m.f)
}

fn utf16_hex(s: &str) -> String {
    s.encode_utf16().map(|u| format!("{u:04X}")).collect()
}

/// Content stream drawing the OCR lines as invisible text (render mode 3).
/// `inv` maps MuPDF page space (y down) to PDF user space.
fn text_layer(o: &PageOcr, inv: &mupdf::Matrix) -> String {
    let mut s = String::from("q\nBT\n3 Tr\n");
    for l in &o.lines {
        let text: String = l.text.chars().filter(|c| !c.is_control()).collect();
        if text.trim().is_empty() {
            continue;
        }
        // A horizontal font, turned the way the text runs. A vertical line runs down
        // the column with the glyph tops facing right: readers then extract one line
        // per column (a vertical-mode font yields one line per glyph in MuPDF). The
        // font has no widths (/W): every glyph advances 1 em (/DW 1000) in any
        // reader, Latin letters too, so the line is scaled to its box by count.
        let b = l.bbox;
        let (ax, ay) = l.advance();
        // (The glyph tops face the text's left: a quarter turn back from its way.)
        let (ux, uy) = (ay, 0.0 - ax);
        let (along, size) = if ax != 0.0 { (b.width(), b.height().max(0.1)) } else { (b.height(), b.width().max(0.1)) };
        let ems = text.chars().count().max(1) as f32;
        let scale = along / (ems * size);
        // The baseline starts where the text does, a little above the foot of the box.
        let foot = size * 0.12;
        let ox = if ax > 0.0 { b.x0 } else if ax < 0.0 { b.x1 } else if ux > 0.0 { b.x0 + foot } else { b.x1 - foot };
        let oy = if ay > 0.0 { b.y0 } else if ay < 0.0 { b.y1 } else if uy > 0.0 { b.y0 + foot } else { b.y1 - foot };
        let (dx, dy) = apply_vec(inv, ax, ay);
        let (vx, vy) = apply_vec(inv, ux, uy);
        let (px, py) = apply_pt(inv, ox, oy);
        let (a, bb, c, d) = (dx * size * scale, dy * size * scale, vx * size, vy * size);
        s.push_str(&format!("/StrataOcrH 1 Tf {a:.4} {bb:.4} {c:.4} {d:.4} {px:.3} {py:.3} Tm <{}> Tj\n", utf16_hex(&text)));
    }
    s.push_str("ET\nQ\n");
    s
}

/// Now as a PDF date (UTC), for `/LastModified`.
fn pdf_date_now() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Civil date from days since 1970-01-01 (H. Hinnant's days_from_civil inverted).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("D:{y:04}{m:02}{d:02}{:02}{:02}{:02}Z", rem / 3600, rem / 60 % 60, rem % 60)
}

/// The OCR record StrataPDF wrote into page `p` ([`PIECE_KEY`]), if any.
fn read_record(pdf: &mupdf::pdf::PdfDocument, p: i32) -> Option<PageOcr> {
    let pobj = pdf.find_page(p).ok()?;
    let pi = pobj.get_dict("PieceInfo").ok()??;
    let pi = pi.resolve().ok()?.unwrap_or(pi);
    let entry = pi.get_dict(PIECE_KEY).ok()??;
    let entry = entry.resolve().ok()?.unwrap_or(entry);
    let data = entry.get_dict("Private").ok()??.read_stream().ok()?;
    let mut rec: PageOcr = serde_json::from_slice(&data).ok()?;
    rec.page = p as u32;
    rec.forced = true;
    Some(rec)
}

/// Store the page's OCR record under its `/PieceInfo` ([`PIECE_KEY`]), replacing an
/// earlier one. Recorded as `forced`: the text layer of the page is this OCR text now,
/// and the record (with its blocks and regions) reads better than the layer.
fn embed_record(pdf: &mut mupdf::pdf::PdfDocument, pobj: &mut mupdf::pdf::PdfObject, o: &PageOcr) -> Result<(), mupdf::Error> {
    use mupdf::pdf::PdfObject;
    let rec = PageOcr { forced: true, ..o.clone() };
    let json = serde_json::to_vec(&rec).unwrap_or_default();
    let stream = pdf.add_stream(&mupdf::Buffer::from_bytes(&json)?, None, false)?;
    let date = pdf_date_now();
    let mut entry = pdf.new_dict()?;
    entry.dict_put("LastModified", PdfObject::new_string(&date)?)?;
    entry.dict_put("Private", stream)?;
    match pobj.get_dict("PieceInfo")? {
        Some(pi) => {
            let mut pi = pi.resolve()?.unwrap_or(pi);
            pi.dict_put(PIECE_KEY, entry)?;
        }
        None => {
            let mut pi = pdf.new_dict()?;
            pi.dict_put(PIECE_KEY, entry)?;
            pobj.dict_put("PieceInfo", pi)?;
        }
    }
    // (A page with /PieceInfo must have /LastModified.)
    pobj.dict_put("LastModified", PdfObject::new_string(&date)?)?;
    Ok(())
}

/// Resolution at which a page is drawn to check that taking out its hidden text
/// leaves it as it was.
const CHECK_DPI: f32 = 100.0;

/// Page `page` drawn in gray at [`CHECK_DPI`].
fn render_gray(pdf: &mupdf::pdf::PdfDocument, page: u32) -> Result<(u32, u32, Vec<u8>), mupdf::Error> {
    let pg = pdf.load_page(page as i32)?;
    let s = CHECK_DPI / 72.0;
    let pm = pg.to_pixmap(&mupdf::Matrix::new_scale(s, s), &mupdf::Colorspace::device_gray(), false, false)?;
    Ok((pm.width(), pm.height(), pm.samples().to_vec()))
}

/// Two drawings of a page agree (up to faint anti-aliasing).
fn same_drawing(a: &(u32, u32, Vec<u8>), b: &(u32, u32, Vec<u8>)) -> bool {
    a.0 == b.0 && a.1 == b.1 && a.2.len() == b.2.len() && a.2.iter().zip(&b.2).all(|(x, y)| x.abs_diff(*y) <= 24)
}

/// A content stream holding `body` within q/Q.
fn wrapped(pdf: &mut mupdf::pdf::PdfDocument, body: &[u8]) -> Result<mupdf::pdf::PdfObject, mupdf::Error> {
    let mut b = Vec::with_capacity(body.len() + 8);
    b.extend_from_slice(b"q\n");
    b.extend_from_slice(body);
    b.extend_from_slice(b"\nQ\n");
    pdf.add_stream(&mupdf::Buffer::from_bytes(&b)?, None, false)
}

/// What [`add_text_layer`] did to the page's own text.
#[derive(Clone, Copy, Debug, Default)]
struct LayerChange {
    removed: crate::pdfcontent::Removed,
    /// Hidden text left in place because taking it out changed how the page looks.
    left: usize,
}

/// Give page `page` the OCR text as an invisible text layer and store the OCR record
/// with it. When the OCR replaces the page's text (`forced`: another program's OCR, or
/// ours from an earlier save), the hidden text the page has is taken out first (see
/// [`crate::pdfcontent`]), as long as the page then draws as before: all of it, else
/// the invisible text alone, else none. A page on which the OCR found no text only
/// gets the record, so that it is not read again.
fn add_text_layer(pdf: &mut mupdf::pdf::PdfDocument, page: u32, o: &PageOcr, font: &mupdf::pdf::PdfObject) -> Result<LayerChange, mupdf::Error> {
    use crate::pdfcontent::{Hidden, page_contents, page_resources, strip_hidden_text};
    let mut pobj = pdf.find_page(page as i32)?;
    if !o.has_text() {
        embed_record(pdf, &mut pobj, o)?;
        return Ok(LayerChange::default());
    }
    let ctm = pobj.page_ctm()?;
    let Some(inv) = ctm.invert() else { return Ok(LayerChange::default()) };
    // Resources: the page gets its own dictionary if it only inherits one.
    // (`try_clone` deep-copies, so dictionaries are completed before insertion.)
    let own = pobj.get_dict("Resources")?;
    let has_own = own.is_some();
    let mut res = match own {
        Some(r) => r.resolve()?.unwrap_or(r),
        None => match pobj.get_dict_inheritable("Resources")? {
            Some(i) => i.resolve()?.unwrap_or(i).copy_dict()?,
            None => pdf.new_dict()?,
        },
    };
    match res.get_dict("Font")? {
        Some(f) => {
            let mut f = f.resolve()?.unwrap_or(f);
            f.dict_put("StrataOcrH", font.try_clone()?)?;
        }
        None => {
            let mut f = pdf.new_dict()?;
            f.dict_put("StrataOcrH", font.try_clone()?)?;
            res.dict_put("Font", f)?;
        }
    }
    if !has_own {
        pobj.dict_put("Resources", res)?;
    }

    let original = if o.forced { page_contents(&pobj)? } else { Vec::new() };
    let resources = page_resources(&pobj);
    let all = strip_hidden_text(&original, &resources, Hidden::All);
    let mut change = LayerChange::default();
    let mut contents = None;
    if all.1.total() > 0 {
        let old = pobj.get_dict("Contents")?;
        let before = render_gray(pdf, page)?;
        let hidden = all.1.total();
        let invisible = strip_hidden_text(&original, &resources, Hidden::Invisible);
        let mut tries = vec![all];
        if invisible.1.total() > 0 && invisible.1 != tries[0].1 {
            tries.push(invisible);
        }
        for (kept, removed) in tries {
            let mut arr = pdf.new_array()?;
            arr.array_push(wrapped(pdf, &kept)?)?;
            pobj.dict_put("Contents", arr.try_clone()?)?;
            if same_drawing(&before, &render_gray(pdf, page)?) {
                change.removed = removed;
                contents = Some(arr);
                break;
            }
        }
        change.left = hidden - change.removed.total();
        if contents.is_none() {
            match old {
                Some(old) => pobj.dict_put("Contents", old)?,
                None => pobj.dict_delete("Contents")?,
            }
        }
    }
    let mut contents = match contents {
        Some(c) => c,
        None => {
            // The content streams stay as they are, wrapped in q/Q so that their graphics
            // state cannot leak into ours.
            let mut c = pdf.new_array()?;
            c.array_push(pdf.add_stream(&mupdf::Buffer::from_bytes(b"q\n")?, None, false)?)?;
            if let Some(old) = pobj.get_dict("Contents")? {
                let resolved = old.resolve()?.unwrap_or(old.try_clone()?);
                if resolved.is_array()? {
                    for i in 0..resolved.len()? as i32 {
                        if let Some(item) = resolved.get_array(i)? {
                            c.array_push(item)?;
                        }
                    }
                } else {
                    c.array_push(old)?;
                }
            }
            c.array_push(pdf.add_stream(&mupdf::Buffer::from_bytes(b"Q\n")?, None, false)?)?;
            c
        }
    };
    contents.array_push(pdf.add_stream(&mupdf::Buffer::from_bytes(text_layer(o, &inv).as_bytes())?, None, false)?)?;
    pobj.dict_put("Contents", contents)?;
    embed_record(pdf, &mut pobj, o)?;
    Ok(change)
}

/// Whether page `p` takes the OCR text as its text layer: when its own is unusable,
/// or when the OCR replaces it (`forced`) on a scan. A born-digital page OCR'd on
/// request keeps its own text alone (search would find everything twice).
fn takes_layer(eng: &Engine, p: u32, forced: bool) -> bool {
    if forced && has_embedded_ocr(eng, p) {
        return true;
    }
    let Ok(pg) = eng.load_page(p as i32) else { return false };
    let Ok(b) = pg.bounds() else { return false };
    let Ok(tp) = pg.to_text_page(reflow_flags()) else { return true };
    let rich = RichPage::from_page(&pg, &tp, b.width(), b.height());
    crate::reflow::needs_ocr(&rich).is_some() || (forced && crate::reflow::scanned_with_text(&rich))
}

/// What [`write_searchable`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SearchableReport {
    /// Pages that got an OCR text layer.
    pub pages: usize,
    /// Pages on which the OCR found no text: they keep their content and only get the
    /// OCR record.
    pub empty: usize,
    /// Of those, pages whose earlier hidden text was taken out.
    pub replaced: usize,
    /// Pages that kept some hidden text, because taking it out changed how they look.
    pub kept_hidden: usize,
    /// Text-showing operators taken out, by why their text was hidden.
    pub removed: crate::pdfcontent::Removed,
}

/// Write `src` to `dest` with the OCR text of `store` as an invisible text layer on
/// every OCR'd page whose own text layer is unusable, and on every scan whose text the
/// OCR replaces (`forced`), whose old hidden text is taken out first; with `only`, on
/// those of its pages alone ([`add_text_layer`]). Each such page also keeps its OCR record ([`PIECE_KEY`]),
/// which StrataPDF reads on opening the file, so the OCR is never needed again.
/// Encryption is removed. Blocking. `dest` must not be `src`.
pub fn write_searchable(src: &Path, password: Option<&str>, store: &OcrStore, only: Option<&[u32]>, dest: &Path) -> Result<SearchableReport, String> {
    let (eng, _) = open_engine(src, password).map_err(|e| e.to_string())?;
    let n = eng.page_count().map_err(|e| e.to_string())?.max(0) as u32;
    let pages: Vec<u32> = (0..n)
        .filter(|p| only.is_none_or(|o| o.contains(p)))
        .filter(|&p| store.get(p).is_some_and(|o| takes_layer(&eng, p, o.forced)))
        .collect();
    let Engine::Pdf(mut pdf) = eng else { return Err("PDF 以外の形式にはテキスト層を追加できません".into()) };
    let e = |e: mupdf::Error| e.to_string();
    let font = mupdf::Font::new_cjk(mupdf::CjkFontOrdering::AdobeJapan).map_err(e)?;
    let fonts = pdf.add_cjk_font(&font, mupdf::CjkFontOrdering::AdobeJapan, mupdf::WriteMode::Horizontal, false).map_err(e)?;
    let mut report = SearchableReport::default();
    for &p in &pages {
        if let Some(o) = store.get(p) {
            let c = add_text_layer(&mut pdf, p, &o, &fonts).map_err(|err| format!("{} ページ: {err}", p + 1))?;
            if !o.has_text() {
                report.empty += 1;
                continue;
            }
            report.pages += 1;
            report.replaced += usize::from(c.removed.total() > 0);
            report.kept_hidden += usize::from(c.left > 0);
            report.removed.invisible += c.removed.invisible;
            report.removed.transparent += c.removed.transparent;
            report.removed.covered += c.removed.covered;
        }
    }
    let mut opts = mupdf::pdf::PdfWriteOptions::default();
    opts.set_garbage_level(1).set_compress(true).set_encryption(mupdf::pdf::Encryption::None);
    pdf.save_with_options(&dest.to_string_lossy(), opts).map_err(e)?;
    Ok(report)
}

impl Document {
    /// Recognition quality of the text that another program's OCR left on the scanned
    /// pages (`None` without such pages); pages read by our OCR are left out. Blocking:
    /// call from a background thread.
    pub fn foreign_ocr_quality(&self) -> Option<crate::ocrq::LayerQuality> {
        let (eng, _) = open_engine(&self.info().path, self.password().as_deref()).ok()?;
        let store = self.ocr_store().clone();
        let mut texts = Vec::new();
        for p in 0..self.page_count() as u32 {
            let Ok(pg) = eng.load_page(p as i32) else { continue };
            let Ok(b) = pg.bounds() else { continue };
            let Ok(tp) = pg.to_text_page(reflow_flags() & !mupdf::TextPageFlags::TABLE_HUNT) else { continue };
            let rich = RichPage::from_page(&pg, &tp, b.width(), b.height());
            let ours = store.get(p).is_some_and(|o| o.forced) || crate::reflow::needs_ocr(&rich).is_some();
            if !ours && crate::reflow::scanned_with_text(&rich) {
                texts.push(crate::reflow::page_text(&rich));
            }
        }
        crate::ocrq::LayerQuality::assess_document(&texts, self.page_count())
    }

    /// Save a copy that is searchable elsewhere; see [`write_searchable`].
    /// Returns the number of pages that got a text layer.
    pub fn save_searchable_pdf(&self, dest: &Path) -> Result<usize, String> {
        self.write_searchable_pdf(dest).map(|r| r.pages)
    }

    /// [`write_searchable`] of this document and its OCR results. Blocking: call from
    /// a background thread. `dest` must not be the open file.
    pub fn write_searchable_pdf(&self, dest: &Path) -> Result<SearchableReport, String> {
        write_searchable(&self.info().path, self.password().as_deref(), self.ocr_store(), None, dest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mupdf::pdf::{PdfDocument, PdfObject};
    use mupdf::{Buffer, Colorspace, Font, Image, Pixmap, SimpleFontEncoding};

    #[test]
    fn pdf_dates() {
        let s = super::pdf_date_now();
        assert_eq!(s.len(), 17);
        assert!(s.starts_with("D:20") && s.ends_with('Z'));
    }

    /// A 600 x 800 page drawing `content` with a gray page image (`/Im0`), Helvetica
    /// (`/F1`) and a graphics state of fill alpha 0 (`/Clear`).
    fn scan_page(pdf: &mut PdfDocument, content: &str) {
        let mut pm = Pixmap::new_with_w_h(&Colorspace::device_gray(), 60, 80, false).unwrap();
        pm.samples_mut().fill(230);
        pm.samples_mut()[20 * 60 + 10..20 * 60 + 50].fill(20);
        let img = pdf.add_image(&Image::from_pixmap(&pm).unwrap()).unwrap();
        let font = pdf.add_simple_font(&Font::new("Helvetica").unwrap(), SimpleFontEncoding::Latin).unwrap();
        let mut clear = pdf.new_dict().unwrap();
        clear.dict_put("ca", PdfObject::new_real(0.0).unwrap()).unwrap();
        let mut res = pdf.new_dict().unwrap();
        for (key, name, val) in [("XObject", "Im0", img), ("Font", "F1", font), ("ExtGState", "Clear", clear)] {
            let mut d = pdf.new_dict().unwrap();
            d.dict_put(name, val).unwrap();
            res.dict_put(key, d).unwrap();
        }
        let n = pdf.page_count().unwrap();
        pdf.new_page((600.0f32, 800.0f32)).unwrap();
        let stream = pdf.add_stream(&Buffer::from_bytes(content.as_bytes()).unwrap(), None, false).unwrap();
        let mut page = pdf.find_page(n).unwrap();
        page.dict_put("Resources", res).unwrap();
        page.dict_put("Contents", stream).unwrap();
    }

    fn line(text: &str, x0: f32, y0: f32, x1: f32, y1: f32) -> OcrTextLine {
        OcrTextLine { bbox: RectF { x0, y0, x1, y1 }, text: text.into(), vertical: false, block: None, kind: None, turn: 0 }
    }

    #[test]
    fn text_in_figures_is_searchable_but_not_running_text() {
        let mut body = line("Results of the survey", 50.0, 50.0, 300.0, 62.0);
        body.kind = Some("Main".into());
        let mut cell = line("Sample 12", 80.0, 200.0, 160.0, 210.0);
        cell.kind = Some("InFigure".into());
        let o = PageOcr {
            page: 0,
            forced: false,
            engine: strata_ocr::ndl::ENGINE.into(),
            vertical: false,
            lines: vec![body, cell],
            regions: vec![OcrRegionInfo { bbox: RectF { x0: 60.0, y0: 180.0, x1: 400.0, y1: 400.0 }, kind: "Table".into() }],
        };
        let rich = o.to_rich(500.0, 700.0);
        let texts: Vec<String> = rich
            .blocks
            .iter()
            .filter_map(|b| match b {
                RichBlock::Text { lines, .. } => Some(lines.iter().flat_map(|l| l.chars.iter().map(|c| c.c)).collect()),
                _ => None,
            })
            .collect();
        assert_eq!(texts, ["Results of the survey"]);
        assert!(rich.blocks.iter().any(|b| matches!(b, RichBlock::Image { .. })));
        assert_eq!(o.layout_classes().len(), 1);
        assert_eq!(o.to_page_text().blocks.len(), 2);
        assert_eq!(o.search("sample 12").len(), 1);
    }

    /// Lines of text of a page: (text, left of the first character, right of the last).
    fn text_lines(pdf: &mupdf::Document, page: i32) -> Vec<(String, f32, f32)> {
        let tp = pdf.load_page(page).unwrap().to_text_page(mupdf::TextPageFlags::empty()).unwrap();
        let mut out = Vec::new();
        for b in tp.blocks() {
            for l in b.lines() {
                let cs: Vec<_> = l.chars().collect();
                let (Some(first), Some(last)) = (cs.first(), cs.last()) else { continue };
                out.push((cs.iter().filter_map(|c| c.char()).collect::<String>().trim().to_string(), first.quad().ul.x, last.quad().ur.x));
            }
        }
        out
    }

    #[test]
    fn searchable_layer_replaces_hidden_text() {
        let dir = std::env::temp_dir().join(format!("strata-searchable-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (src, dest) = (dir.join("scan.pdf"), dir.join("out.pdf"));
        let mut pdf = PdfDocument::new();
        // Another program's OCR text under the page image, invisible over it, and
        // fully transparent over it; a stamp in the bottom margin stays.
        scan_page(
            &mut pdf,
            concat!(
                "BT /F1 12 Tf 100 600 Td (under) Tj ET q 600 0 0 800 0 0 cm /Im0 Do Q\n",
                "q BT /F1 12 Tf 3 Tr 100 500 Td (invisible) Tj ET Q q /Clear gs BT /F1 12 Tf 100 400 Td (clear) Tj ET Q\n",
                "BT /F1 8 Tf 20 20 Td (stamp) Tj ET",
            ),
        );
        // Text before an image that does not reach it: taking it out would show, so
        // only the invisible text goes.
        scan_page(&mut pdf, "BT /F1 12 Tf 100 100 Td (margin) Tj ET q 600 0 0 600 0 200 cm /Im0 Do Q BT /F1 12 Tf 3 Tr 100 500 Td (inv) Tj ET");
        // A page without a usable text layer, whose few hidden words stay (the OCR adds
        // to the page, it does not replace another program's), and one where the OCR
        // finds no text at all.
        scan_page(&mut pdf, "BT /F1 12 Tf 100 600 Td (mark) Tj ET q 600 0 0 800 0 0 cm /Im0 Do Q");
        scan_page(&mut pdf, "q 600 0 0 800 0 0 cm /Im0 Do Q");
        pdf.save(src.to_str().unwrap()).unwrap();

        let store = OcrStore::embedded(&src, None);
        assert!(store.is_empty());
        for p in 0..4 {
            let lines = if p == 3 { Vec::new() } else { vec![line("Hello OCR text", 100.0, 100.0, 400.0, 120.0)] };
            store.insert(PageOcr { page: p, forced: p < 2, engine: "test".into(), vertical: false, lines, regions: Vec::new() });
        }
        let r = write_searchable(&src, None, &store, None, &dest).unwrap();
        assert_eq!((r.pages, r.empty, r.replaced, r.kept_hidden), (3, 1, 2, 1));
        assert_eq!(r.removed, crate::pdfcontent::Removed { invisible: 2, transparent: 1, covered: 1 });

        let (a, b) = (mupdf::Document::open(src.to_str().unwrap()).unwrap(), mupdf::Document::open(dest.to_str().unwrap()).unwrap());
        let (Ok(Engine::Pdf(before)), Ok(Engine::Pdf(after))) = (open_engine(&src, None).map(|e| e.0), open_engine(&dest, None).map(|e| e.0)) else { panic!() };
        for p in 0..4 {
            assert!(same_drawing(&render_gray(&before, p).unwrap(), &render_gray(&after, p).unwrap()), "page {p} draws differently");
        }
        let t0 = text_lines(&b, 0);
        let texts: Vec<&str> = t0.iter().map(|l| l.0.as_str()).collect();
        assert!(texts.contains(&"Hello OCR text") && texts.contains(&"stamp"), "{texts:?}");
        assert!(!texts.iter().any(|t| t.contains("under") || t.contains("invisible") || t.contains("clear")), "{texts:?}");
        // The line fills its box: every glyph of the font advances 1 em.
        let (_, x0, x1) = t0.iter().find(|l| l.0 == "Hello OCR text").unwrap();
        assert!((x0 - 100.0).abs() < 1.0 && (x1 - 400.0).abs() < 1.0, "{x0} {x1}");
        let t1: Vec<String> = text_lines(&b, 1).into_iter().map(|l| l.0).collect();
        assert!(t1.contains(&"margin".to_string()) && !t1.contains(&"inv".to_string()), "{t1:?}");
        assert!(text_lines(&a, 0).iter().any(|l| l.0 == "invisible"));
        let t2: Vec<String> = text_lines(&b, 2).into_iter().map(|l| l.0).collect();
        assert!(t2.contains(&"mark".to_string()) && t2.contains(&"Hello OCR text".to_string()), "{t2:?}");
        assert!(text_lines(&b, 3).is_empty());

        // The file carries its OCR: the records come back, as replacing the page's text.
        let back = OcrStore::embedded(&dest, None);
        assert_eq!(back.len(), 4);
        assert!(back.get(3).is_some_and(|o| !o.has_text()));
        let rec = back.get(0).unwrap();
        assert!(rec.forced && rec.lines[0].text == "Hello OCR text");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn turned_lines_are_written_turned() {
        let dir = std::env::temp_dir().join(format!("strata-turned-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (src, dest) = (dir.join("scan.pdf"), dir.join("out.pdf"));
        let mut pdf = PdfDocument::new();
        scan_page(&mut pdf, "q 600 0 0 800 0 0 cm /Im0 Do Q");
        pdf.save(src.to_str().unwrap()).unwrap();
        // A table printed sideways, read turned: its lines run down or up the page; and
        // a line upside down.
        let turned = |text: &str, b: [f32; 4], turn: u16| OcrTextLine { turn, ..line(text, b[0], b[1], b[2], b[3]) };
        let lines = vec![
            turned("Running down", [100.0, 100.0, 112.0, 340.0], 90),
            turned("Running up", [200.0, 100.0, 212.0, 300.0], 270),
            turned("Upside down", [100.0, 500.0, 320.0, 512.0], 180),
        ];
        let o = PageOcr { page: 0, forced: false, engine: "test".into(), vertical: false, lines, regions: Vec::new() };
        // Characters run the way the text does; the reflow sees turned text.
        let firsts: Vec<RectF> = o.lines.iter().map(|l| char_boxes(l)[0].1).collect();
        assert!(firsts[0].y0 == 100.0 && firsts[1].y1 == 300.0 && firsts[2].x1 == 320.0, "{firsts:?}");
        let rich = o.to_rich(600.0, 800.0);
        let dirs: Vec<[f32; 2]> = rich.blocks.iter().flat_map(|b| match b {
            RichBlock::Text { lines, .. } => lines.iter().map(|l| l.dir).collect(),
            _ => Vec::new(),
        }).collect();
        assert_eq!(dirs, [[0.0, 1.0], [0.0, -1.0], [-1.0, 0.0]]);
        let store = OcrStore::embedded(&src, None);
        store.insert(o);
        write_searchable(&src, None, &store, None, &dest).unwrap();

        // Each line comes back whole from the text layer, its first letter where the
        // text starts.
        let doc = mupdf::Document::open(dest.to_str().unwrap()).unwrap();
        let tp = doc.load_page(0).unwrap().to_text_page(mupdf::TextPageFlags::empty()).unwrap();
        let mut found = Vec::new();
        for b in tp.blocks() {
            for l in b.lines() {
                let cs: Vec<_> = l.chars().collect();
                let Some(first) = cs.first() else { continue };
                let q = first.quad();
                found.push((cs.iter().filter_map(|c| c.char()).collect::<String>().trim().to_string(), (q.ul.x + q.lr.x) / 2.0, (q.ul.y + q.lr.y) / 2.0));
            }
        }
        let at = |t: &str| found.iter().find(|f| f.0 == t).map(|f| (f.1, f.2)).unwrap_or_else(|| panic!("{t} not in {found:?}"));
        let (x, y) = at("Running down");
        assert!((95.0..117.0).contains(&x) && y < 130.0, "{x} {y}");
        let (x, y) = at("Running up");
        assert!((195.0..217.0).contains(&x) && y > 270.0, "{x} {y}");
        let (x, y) = at("Upside down");
        assert!(x > 290.0 && (495.0..517.0).contains(&y), "{x} {y}");
        // The record keeps the turns.
        let back = OcrStore::embedded(&dest, None);
        assert_eq!(back.get(0).unwrap().lines.iter().map(|l| l.turn).collect::<Vec<_>>(), [90, 270, 180]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
