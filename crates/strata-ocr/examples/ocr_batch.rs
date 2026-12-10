//! ocr_batch <model dir> <cpu|gpu> <list> <out.jsonl>: OCR many page images with the
//! models of a directory (files named as in the model set) and write one JSON line per
//! page, to compare model versions without touching the app's models and OCR cache.
//! The list has one "image[<TAB>detail image]" per line.
//!
//! With the `stockmark` feature and STRATA_ACCURATE=1, the accurate engine reads the
//! pages: Stockmark-OCR from the installed model set, NDLOCR-Lite from <model dir>.
//! STRATA_TRACE=<file> also writes NDLOCR's and the model's readings of each page there,
//! for `stockmark_replay` to put together again without the model.
use std::io::Write;
use strata_ocr::{Device, OcrEngine, OcrPage, models, ndl::NdlOcr};

/// Reads a page (and the detail image): the page, and what to write to the trace.
type Reader = Box<dyn Fn(&image::RgbImage, Option<&image::RgbImage>) -> (OcrPage, Option<serde_json::Value>)>;

fn main() {
    env_logger::init();
    let a: Vec<String> = std::env::args().collect();
    let dev = if a[2] == "cpu" { Device::Cpu } else { Device::Gpu };
    let mut set = models::set("ndlocr-lite").unwrap();
    // (An absolute path as the id replaces the model root. Sizes are those of the
    // files there: they are compared, not downloaded.)
    set.id = std::fs::canonicalize(&a[1]).unwrap().to_string_lossy().into_owned();
    for f in &mut set.files {
        f.size = std::fs::metadata(std::path::Path::new(&a[1]).join(&f.name)).unwrap().len();
    }
    let read: Reader = if std::env::var_os("STRATA_ACCURATE").is_some() {
        accurate(&set, dev)
    } else {
        let ocr = NdlOcr::load(&set, dev).unwrap();
        eprintln!("models {} device={:?}", set.id, ocr.device_used);
        Box::new(move |img, detail| (ocr.recognize_detailed(img, detail).unwrap(), None))
    };
    let mut out = std::io::BufWriter::new(std::fs::File::create(&a[4]).unwrap());
    let mut trace = std::env::var_os("STRATA_TRACE").map(|p| std::io::BufWriter::new(std::fs::File::create(p).unwrap()));
    let mut total = std::time::Duration::ZERO;
    let mut pages = 0;
    for l in std::fs::read_to_string(&a[3]).unwrap().lines().filter(|l| !l.trim().is_empty()) {
        let mut f = l.split('\t');
        let path = f.next().unwrap();
        let img = image::open(path).unwrap().to_rgb8();
        let detail = f.next().map(|p| image::open(p).unwrap().to_rgb8());
        let t = std::time::Instant::now();
        let (page, traced) = read(&img, detail.as_ref());
        let dt = t.elapsed();
        total += dt;
        pages += 1;
        writeln!(out, "{}", serde_json::json!({ "image": path, "ms": dt.as_millis() as u64, "page": page })).unwrap();
        if let (Some(w), Some(mut v)) = (trace.as_mut(), traced) {
            v["image"] = serde_json::json!(path);
            v["ms"] = serde_json::json!(dt.as_millis() as u64);
            writeln!(w, "{v}").unwrap();
        }
        if pages % 20 == 0 {
            eprintln!("{pages} pages, {:.2} s/page", total.as_secs_f64() / pages as f64);
        }
    }
    out.flush().unwrap();
    if let Some(w) = trace.as_mut() {
        w.flush().unwrap();
    }
    eprintln!("DONE {pages} pages, {:.2} s/page", total.as_secs_f64() / pages.max(1) as f64);
}

#[cfg(feature = "stockmark")]
fn accurate(ndl: &models::ModelSet, dev: Device) -> Reader {
    let set = models::set(strata_ocr::stockmark::SET_ID).unwrap();
    assert!(set.is_installed(), "install the model set {} first", set.id);
    let ocr = strata_ocr::stockmark::StockmarkOcr::load(&set, ndl, dev).unwrap();
    eprintln!("accurate engine on {}", ocr.device());
    Box::new(move |img, detail| {
        let (page, ndl, readings) = ocr.recognize_traced(img, detail).unwrap();
        (page, Some(serde_json::json!({ "ndl": ndl, "readings": readings })))
    })
}

#[cfg(not(feature = "stockmark"))]
fn accurate(_: &models::ModelSet, _: Device) -> Reader {
    panic!("built without the stockmark feature")
}
