//! What a document's text layer is like, page by page, for deciding what to OCR
//! (`StrataPDF-cli check`, and the default scope of `StrataPDF-cli ocr`).

use std::path::Path;

use crate::doc::{open_engine, Engine};
use crate::ocr::OcrScope;
use crate::ocrq::LayerQuality;
use crate::pdfcontent::{self, TextShows};
use crate::reflow::OcrNeed;
use crate::rich::{reflow_flags, RichPage};

/// The text layer of one page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageLayer {
    /// Text the page draws itself (born digital), or nothing to read.
    Text,
    /// A scan without text.
    NoText,
    /// A page without text whose letters are drawn as outlines (vector paths).
    Outlined,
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
            PageLayer::Outlined => "outlined",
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
        } else if self.count(PageLayer::NoText) + self.count(PageLayer::Outlined) + self.count(PageLayer::BrokenFont) + self.poor_pages() > 0 {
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
        if self.count(PageLayer::Outlined) > 0 {
            out.push("outlined-text");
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
        let a = if let Some(need) = crate::reflow::ocr_need(&rich) {
            let layer = match need {
                OcrNeed::Scan => PageLayer::NoText,
                OcrNeed::Outlined => PageLayer::Outlined,
                OcrNeed::BrokenFont => PageLayer::BrokenFont,
            };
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

#[cfg(test)]
mod tests {
    use super::*;
    use mupdf::pdf::PdfDocument;
    use mupdf::{Buffer, Font, SimpleFontEncoding};

    fn page(pdf: &mut PdfDocument, content: &str) {
        let font = pdf.add_simple_font(&Font::new("Helvetica").unwrap(), SimpleFontEncoding::Latin).unwrap();
        let mut fonts = pdf.new_dict().unwrap();
        fonts.dict_put("F1", font).unwrap();
        let mut res = pdf.new_dict().unwrap();
        res.dict_put("Font", fonts).unwrap();
        let n = pdf.page_count().unwrap();
        pdf.new_page((600.0f32, 800.0f32)).unwrap();
        let stream = pdf.add_stream(&Buffer::from_bytes(content.as_bytes()).unwrap(), None, false).unwrap();
        let mut p = pdf.find_page(n).unwrap();
        p.dict_put("Resources", res).unwrap();
        p.dict_put("Contents", stream).unwrap();
    }

    /// `n` filled shapes the size of letters, in rows.
    fn letters(n: usize) -> String {
        (0..n).map(|i| format!("{} {} 6 8 re f\n", 60 + (i % 40) * 12, 700 - (i / 40) * 14)).collect()
    }

    #[test]
    fn text_drawn_as_outlines_needs_ocr() {
        let dir = std::env::temp_dir().join(format!("strata-outlined-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("outlined.pdf");
        let mut pdf = PdfDocument::new();
        // Letters drawn as paths; a figure (a frame and a few marks); a blank page; and
        // a page of text with many small shapes (a chart with its labels).
        page(&mut pdf, &letters(400));
        page(&mut pdf, &format!("50 50 500 700 re S\n{}", letters(60)));
        page(&mut pdf, "");
        page(&mut pdf, &format!("BT /F1 12 Tf 100 300 Td (A chart with labels that are set in a font) Tj ET\n{}", letters(400)));
        pdf.save(src.to_str().unwrap()).unwrap();

        let a = assess(&src, None).unwrap();
        let layers: Vec<PageLayer> = a.pages.iter().map(|p| p.layer).collect();
        assert_eq!(layers, [PageLayer::Outlined, PageLayer::Text, PageLayer::Text, PageLayer::Text]);
        assert_eq!(a.findings(), ["outlined-text"]);
        assert_eq!(a.suggested_scope(), Some(OcrScope::Needed));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
