//! page_turns <list.txt>: the pages carrying StrataPDF's OCR record that the engine now
//! reads turned (a table printed sideways, a scan upside down), for documents OCR'd
//! before it turned pages. One path per line in the list; a JSON line per document on
//! stdout: {"path", "pages", "checked", "turned": [[page, turn], ...], "ms"}. Pages
//! read by a turning engine already (r3 on) are skipped.
use std::io::Write;

use serde_json::json;
use strata_core::ocr::{models, Device, OcrStore, OCR_DPI};

fn main() {
    strata_core::fonts::install();
    let list = std::fs::read_to_string(std::env::args().nth(1).expect("list")).expect("list");
    let set = models::set("ndlocr-lite").unwrap();
    let ocr = strata_ocr::ndl::NdlOcr::load(&set, Device::Cpu).unwrap();
    let mut out = std::io::stdout();
    for path in list.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let t = std::time::Instant::now();
        let store = OcrStore::embedded(path.as_ref(), None);
        let doc = match mupdf::Document::open(path) {
            Ok(d) => d,
            Err(e) => {
                let _ = writeln!(out, "{}", json!({"path": path, "error": e.to_string()}));
                continue;
            }
        };
        let pages = doc.page_count().unwrap_or(0);
        let (mut checked, mut turned, mut errors) = (0usize, Vec::new(), Vec::new());
        for p in 0..pages {
            let Some(rec) = store.get(p as u32) else { continue };
            let turning = rec.engine.rsplit(' ').next().and_then(|v| v.strip_prefix('r')).and_then(|n| n.parse::<u32>().ok()).is_some_and(|n| n >= 3);
            if !rec.has_text() || turning {
                continue;
            }
            let img = doc
                .load_page(p)
                .and_then(|pg| pg.to_display_list(false))
                .map_err(|e| e.to_string())
                .and_then(|dl| strata_core::render::render_page_rgb(&dl, OCR_DPI / 72.0, false))
                .and_then(|(w, h, rgb)| image::RgbImage::from_raw(w, h, rgb).ok_or_else(|| "bad image".to_string()));
            match img.and_then(|img| ocr.turn_of(&img).map_err(|e| e.to_string())) {
                Ok(turn) => {
                    checked += 1;
                    if turn != 0 {
                        turned.push(json!([p, turn]));
                    }
                }
                Err(e) => errors.push(json!([p, e])),
            }
        }
        let _ = writeln!(out, "{}", json!({"path": path, "pages": pages, "checked": checked, "turned": turned, "errors": errors, "ms": t.elapsed().as_millis() as u64}));
        let _ = out.flush();
    }
}
