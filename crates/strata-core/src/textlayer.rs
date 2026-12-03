//! What a document's text layer is like, page by page, for deciding what to OCR
//! (`StrataPDF-cli check`, and the default scope of `StrataPDF-cli ocr`).

use std::path::Path;

use crate::doc::{open_engine, Engine};
use crate::ocr::OcrScope;
use crate::ocrq::LayerQuality;
use crate::pdfcontent::{self, TextShows};
use crate::rich::{reflow_flags, RichPage};

/// The text layer of one page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageLayer {
    /// Text the page draws itself (born digital), or nothing to read.
    Text,
    /// A scan without text.
    NoText,
    /// Text whose fonts cannot be mapped to Unicode.
    BrokenFont,
    /// A scan with another program's OCR text.
    Foreign,
    /// A page whose OCR text StrataPDF wrote into the file.
    Ours,
}

impl PageLayer {
    pub fn name(self) -> &'static str {
        match self {
            PageLayer::Text => "text",
            PageLayer::NoText => "no-text",
            PageLayer::BrokenFont => "broken-font",
            PageLayer::Foreign => "foreign-ocr",
            PageLayer::Ours => "strata-ocr",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct PageAssessment {
    pub layer: PageLayer,
    /// Share of the text that reads like words ([`PageLayer::Foreign`] only, else 1).
    pub quality: f32,
    /// Text-showing operators of the page's own content stream ([`PageLayer::Foreign`] only).
    pub shows: TextShows,
}

/// A page of foreign OCR text this poor is read again even when the document as a
/// whole reads well (the threshold of `OcrScope::Needed`).
pub const POOR_PAGE: f32 = 0.4;

pub struct Assessment {
    pub pages: Vec<PageAssessment>,
    /// Recognition quality of the foreign OCR text, when scans with it are at least
    /// half of the document ([`LayerQuality::assess_document`]).
    pub quality: Option<LayerQuality>,
}

impl Assessment {
    pub fn count(&self, layer: PageLayer) -> usize {
        self.pages.iter().filter(|p| p.layer == layer).count()
    }

    /// Foreign OCR pages whose text is mostly garbage.
    pub fn poor_pages(&self) -> usize {
        self.pages.iter().filter(|p| p.layer == PageLayer::Foreign && p.quality < POOR_PAGE).count()
    }

    /// The foreign OCR text as a whole reads poorly.
    pub fn poor_layer(&self) -> bool {
        self.quality.is_some_and(|q| q.poor())
    }

    /// What OCR would mend: `Scans` when the foreign OCR text reads poorly (all of it is
    /// replaced), `Needed` when some pages have no usable text, `None` when nothing.
    pub fn suggested_scope(&self) -> Option<OcrScope> {
        if self.poor_layer() {
            Some(OcrScope::Scans)
        } else if self.count(PageLayer::NoText) + self.count(PageLayer::BrokenFont) + self.poor_pages() > 0 {
            Some(OcrScope::Needed)
        } else {
            None
        }
    }

    /// Short labels of what is wrong, e.g. `["no-text", "poor-ocr"]`; empty when fine.
    pub fn findings(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.count(PageLayer::NoText) > 0 {
            out.push("no-text");
        }
        if self.count(PageLayer::BrokenFont) > 0 {
            out.push("broken-font");
        }
        if self.poor_layer() {
            out.push("poor-ocr");
        } else if self.poor_pages() > 0 {
            out.push("poor-ocr-pages");
        }
        out
    }
}

/// Whether StrataPDF wrote its OCR into this page (`ocr::embed_record`).
pub(crate) fn has_record(page: &mupdf::pdf::PdfObject) -> bool {
    (|| -> Result<bool, mupdf::Error> {
        let Some(pi) = page.get_dict("PieceInfo")? else { return Ok(false) };
        let pi = pi.resolve()?.unwrap_or(pi);
        Ok(pi.get_dict(crate::ocr::PIECE_KEY)?.is_some())
    })()
    .unwrap_or(false)
}

/// Assess every page of a document. Blocking.
pub fn assess(path: &Path, password: Option<&str>) -> Result<Assessment, String> {
    let (eng, _) = open_engine(path, password).map_err(|e| e.to_string())?;
    let n = eng.page_count().map_err(|e| e.to_string())?.max(0) as u32;
    let mut pages = Vec::with_capacity(n as usize);
    let mut foreign_texts = Vec::new();
    for p in 0..n {
        let none = PageAssessment { layer: PageLayer::Text, quality: 1.0, shows: TextShows::default() };
        let pobj = match &eng {
            Engine::Pdf(pdf) => pdf.find_page(p as i32).ok(),
            Engine::Other(_) => None,
        };
        if pobj.as_ref().is_some_and(has_record) {
            pages.push(PageAssessment { layer: PageLayer::Ours, ..none });
            continue;
        }
        let Ok(pg) = eng.load_page(p as i32) else {
            pages.push(none);
            continue;
        };
        let Ok(b) = pg.bounds() else {
            pages.push(none);
            continue;
        };
        let Ok(tp) = pg.to_text_page(reflow_flags() & !mupdf::TextPageFlags::TABLE_HUNT) else {
            pages.push(none);
            continue;
        };
        let rich = RichPage::from_page(&pg, &tp, b.width(), b.height());
        let a = if let Some(reason) = crate::reflow::needs_ocr(&rich) {
            let layer = if reason.contains("ToUnicode") { PageLayer::BrokenFont } else { PageLayer::NoText };
            PageAssessment { layer, ..none }
        } else if crate::reflow::scanned_with_text(&rich) {
            foreign_texts.push(crate::reflow::page_text(&rich));
            let shows = pobj.as_ref().and_then(|o| pdfcontent::page_contents(o).ok().map(|c| pdfcontent::text_shows(&c, &pdfcontent::page_resources(o)))).unwrap_or_default();
            PageAssessment { layer: PageLayer::Foreign, quality: crate::reflow::ocr_layer_quality(&rich), shows }
        } else {
            none
        };
        pages.push(a);
    }
    let quality = LayerQuality::assess_document(&foreign_texts, n as usize);
    Ok(Assessment { pages, quality })
}
