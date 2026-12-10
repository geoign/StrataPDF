//! OCR engines for StrataPDF.
//!
//! Engines implement [`OcrEngine`] and return lines in reading order with their
//! bounding boxes in image pixels. Model files are downloaded on first use
//! (see [`models`]). The local engine is a Rust port of NDLOCR-Lite (National
//! Diet Library, CC BY 4.0): DEIM layout detection plus PARSeq line recognition,
//! strong on Japanese including vertical text. The accurate engine ([`stockmark`],
//! the `stockmark` feature) reads the page with Stockmark-OCR, a small vision-language
//! model run in llama.cpp, and puts its text on NDLOCR-Lite's lines.
//!
//! Remote engines (an HTTP VLM endpoint, cloud APIs) are a planned extension:
//! they only need another `OcrEngine` implementation.

pub mod formula;
pub mod layout;
pub mod models;
pub mod ndl;
mod order;
pub mod stockmark;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Device {
    Cpu,
    /// DirectML (any DirectX 12 GPU); falls back to CPU if unavailable.
    #[default]
    Gpu,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LineKind {
    Main,
    Caption,
    Advert,
    Note,
    InlineNote,
    Title,
    /// Text inside a figure, chart or table region (labels, cells): searchable, but
    /// not running text.
    InFigure,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RegionKind {
    TextBlock,
    Figure,
    Advert,
    /// Running head (柱).
    Header,
    /// Page number (ノンブル).
    Folio,
    /// Furigana.
    Ruby,
    Chart,
    Equation,
    ChemicalFormula,
    Latin,
    Table,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OcrLine {
    /// x0, y0, x1, y1 in image pixels.
    pub bbox: [f32; 4],
    pub text: String,
    /// Set vertically (Japanese), as the line reads upright; see `turn`.
    pub vertical: bool,
    pub kind: LineKind,
    pub conf: f32,
    /// Index into [`OcrPage::regions`] of the text block holding the line.
    pub block: Option<usize>,
    /// How the line is turned on the page, in degrees clockwise from upright (a page
    /// read turned, [`OcrPage::turn`]): a horizontal line runs down the page at 90
    /// with the letter tops facing right, is upside down at 180 and runs up at 270
    /// with the tops facing left.
    #[serde(default)]
    pub turn: u16,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OcrRegion {
    pub bbox: [f32; 4],
    pub kind: RegionKind,
    pub conf: f32,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct OcrPage {
    pub width: u32,
    pub height: u32,
    /// Lines in reading order.
    pub lines: Vec<OcrLine>,
    pub regions: Vec<OcrRegion>,
    /// Most lines are vertical.
    pub vertical: bool,
    /// The clockwise turn, in degrees, that set the page upright to be read (0 when it
    /// was): a table printed sideways, a page scanned upside down.
    #[serde(default)]
    pub turn: u16,
}

impl OcrPage {
    pub fn text(&self) -> String {
        self.lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>().join("\n")
    }

    /// The page as read after turning it clockwise by `turn` degrees, put back on the
    /// page as it is (`width` × `height` pixels): the boxes move back, and each line
    /// records how it is turned there.
    pub fn unturned(mut self, turn: u16, width: u32, height: u32) -> OcrPage {
        let (w, h) = (width as f32, height as f32);
        let back = |b: [f32; 4]| match turn {
            90 => [b[1], h - b[2], b[3], h - b[0]],
            180 => [w - b[2], h - b[3], w - b[0], h - b[1]],
            270 => [w - b[3], b[0], w - b[1], b[2]],
            _ => b,
        };
        for l in &mut self.lines {
            l.bbox = back(l.bbox);
            l.turn = (360 - turn) % 360;
        }
        for r in &mut self.regions {
            r.bbox = back(r.bbox);
        }
        self.width = width;
        self.height = height;
        self.turn = turn;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn better_readings_are_kept() {
        assert!(rereads(stockmark::ENGINE, ndl::ENGINE));
        assert!(rereads(ndl::ENGINE, "NDLOCR-Lite 1.0"));
        assert!(!rereads(ndl::ENGINE, stockmark::ENGINE));
        assert!(!rereads(ndl::ENGINE, ndl::ENGINE));
        assert!(rereads(stockmark::ENGINE, "Stockmark-OCR Q8_0 + NDLOCR-Lite 2.0.0 r0"));
    }

    #[test]
    fn boxes_of_a_turned_page_go_back() {
        // A 100 × 200 page read turned 90° clockwise (200 × 100): a box near the
        // turned page's top left lies near the page's bottom left.
        let line = OcrLine { bbox: [10.0, 20.0, 60.0, 30.0], text: "abc".into(), vertical: false, kind: LineKind::Main, conf: 1.0, block: None, turn: 0 };
        let page = |turn| OcrPage { width: 0, height: 0, lines: vec![line.clone()], regions: Vec::new(), vertical: false, turn: 0 }.unturned(turn, 100, 200);
        let p = page(90);
        assert_eq!(p.lines[0].bbox, [20.0, 140.0, 30.0, 190.0]);
        assert!(!p.lines[0].vertical && p.lines[0].turn == 270 && p.turn == 90);
        assert_eq!(page(180).lines[0].bbox, [40.0, 170.0, 90.0, 180.0]);
        let p = page(270);
        assert_eq!(p.lines[0].bbox, [70.0, 10.0, 80.0, 60.0]);
        assert_eq!(p.lines[0].turn, 90);
        assert_eq!((p.width, p.height), (100, 200));
    }
}

#[derive(Debug, thiserror::Error)]
pub enum OcrError {
    #[error("model files are not installed: {0}")]
    NotInstalled(String),
    #[error("inference: {0}")]
    Inference(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("download: {0}")]
    Download(String),
    #[error("cancelled")]
    Cancelled,
}

impl From<ort::Error> for OcrError {
    fn from(e: ort::Error) -> Self {
        OcrError::Inference(e.to_string())
    }
}

/// How good a reading by `engine` is, to choose between two readings of one page: the
/// current accurate engine, an older version of it, the current NDLOCR-Lite, anything
/// older.
pub fn engine_rank(engine: &str) -> u8 {
    if engine == stockmark::ENGINE {
        3
    } else if stockmark::is_stockmark(engine) {
        2
    } else if engine == ndl::ENGINE {
        1
    } else {
        0
    }
}

/// Whether `engine` is to read again a page that `cached` read: one read by another
/// engine, unless that reading is the better one (the accurate engine's reading is kept
/// when the standard engine runs).
pub fn rereads(engine: &str, cached: &str) -> bool {
    cached != engine && engine_rank(cached) <= engine_rank(engine)
}

pub trait OcrEngine: Send + Sync {
    fn name(&self) -> &str;
    fn recognize(&self, img: &image::RgbImage) -> Result<OcrPage, OcrError>;

    /// Like [`recognize`](Self::recognize), with the same page rendered at a higher
    /// resolution (`detail`) for lines that read better from it. Boxes are in the
    /// pixels of `img`.
    fn recognize_detailed(&self, img: &image::RgbImage, detail: Option<&image::RgbImage>) -> Result<OcrPage, OcrError> {
        let _ = detail;
        self.recognize(img)
    }
}
