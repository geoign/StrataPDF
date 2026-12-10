//! stockmark_replay <trace.jsonl> <out.jsonl>: put NDLOCR's and Stockmark-OCR's readings
//! saved by `ocr_batch` (STRATA_ACCURATE=1, STRATA_TRACE=<file>) together again, as the
//! accurate engine does, and write the pages like `ocr_batch` (to try changes to the
//! merge in seconds instead of running the model again). Where the merge now asks for a
//! second reading the trace lacks, the first is kept.
use std::io::Write;
use strata_ocr::stockmark::{Reading, read_page};
use strata_ocr::{OcrError, OcrPage};

fn main() {
    env_logger::init();
    let a: Vec<String> = std::env::args().collect();
    let mut out = std::io::BufWriter::new(std::fs::File::create(&a[2]).unwrap());
    let mut pages = 0;
    for line in std::fs::read_to_string(&a[1]).unwrap().lines().filter(|l| !l.trim().is_empty()) {
        let v: serde_json::Value = serde_json::from_str(line).unwrap();
        if std::env::var_os("STMK_DEBUG").is_some() {
            eprintln!("PAGE\t{}", v["image"].as_str().unwrap_or(""));
        }
        let ndl: OcrPage = serde_json::from_value(v["ndl"].clone()).unwrap();
        let readings: Vec<Reading> = serde_json::from_value(v["readings"].clone()).unwrap();
        let page = if readings.is_empty() {
            ndl
        } else {
            let mut saved = readings.into_iter();
            read_page(&ndl, &mut |_| saved.next().ok_or_else(|| OcrError::Inference("not in the trace".into()))).unwrap().0
        };
        writeln!(out, "{}", serde_json::json!({ "image": v["image"], "ms": v["ms"], "page": page })).unwrap();
        pages += 1;
    }
    out.flush().unwrap();
    eprintln!("DONE {pages} pages");
}
