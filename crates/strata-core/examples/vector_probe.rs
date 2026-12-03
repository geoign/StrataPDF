//! vector_probe <file> <page>...: count the vector paths MuPDF collects on pages (1-based),
//! with their sizes, for telling text drawn as outlines from figures.
use mupdf::{Document, TextPageFlags};
use strata_core::rich::{RichBlock, RichPage};

fn main() {
    strata_core::fonts::install();
    let a: Vec<String> = std::env::args().collect();
    let doc = Document::open(&a[1]).unwrap();
    for p in &a[2..] {
        let pno: i32 = p.parse::<i32>().unwrap() - 1;
        let page = doc.load_page(pno).unwrap();
        let b = page.bounds().unwrap();
        let t = std::time::Instant::now();
        let tp = page.to_text_page(TextPageFlags::COLLECT_VECTORS).unwrap();
        let rp = RichPage::from_text_page(&tp, b.width(), b.height());
        let el = t.elapsed();
        let v: Vec<_> = rp.blocks.iter().filter_map(|b| if let RichBlock::Vector { bbox } = b { Some(*bbox) } else { None }).collect();
        let h = b.height();
        let glyph = v.iter().filter(|r| r.height() < h * 0.04 && r.height() > h * 0.003 && r.width() < b.width() * 0.5).count();
        let mut hs: Vec<f32> = v.iter().map(|r| r.height()).collect();
        hs.sort_by(f32::total_cmp);
        let med = hs.get(hs.len() / 2).copied().unwrap_or(0.0);
        println!("page {p}: {} paths, {glyph} glyph-sized, median height {med:.1} of {h:.0}, {el:?}", v.len());
    }
}
