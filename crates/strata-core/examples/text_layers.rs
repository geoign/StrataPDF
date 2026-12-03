//! text_layers <list.txt> [threads]: assess the text layer of many documents (one path
//! per line in the list) in parallel; a JSON line per document on stdout, in the order
//! they finish. Used to find the documents of a library that need OCR.
use std::io::Write;
use std::sync::{Arc, Mutex};

use serde_json::json;
use strata_core::textlayer::{self, PageLayer};

fn main() {
    strata_core::fonts::install();
    let a: Vec<String> = std::env::args().collect();
    let list = std::fs::read_to_string(&a[1]).expect("list");
    let threads: usize = a.get(2).and_then(|t| t.parse().ok()).unwrap_or(8);
    let queue = Arc::new(Mutex::new(list.lines().map(str::to_string).filter(|l| !l.trim().is_empty()).collect::<Vec<_>>().into_iter()));
    let out = Arc::new(Mutex::new(std::io::stdout()));
    let handles: Vec<_> = (0..threads)
        .map(|_| {
            let (queue, out) = (queue.clone(), out.clone());
            std::thread::spawn(move || {
                loop {
                    let Some(path) = queue.lock().unwrap().next() else { return };
                    let t = std::time::Instant::now();
                    let line = match textlayer::assess(path.as_ref(), None) {
                        Ok(r) => {
                            let foreign: Vec<_> = r.pages.iter().filter(|p| p.layer == PageLayer::Foreign).collect();
                            json!({
                                "path": path,
                                "pages": r.pages.len(),
                                "no_text": r.count(PageLayer::NoText),
                                "outlined": r.count(PageLayer::Outlined),
                                "broken_font": r.count(PageLayer::BrokenFont),
                                "foreign": foreign.len(),
                                "ours": r.count(PageLayer::Ours),
                                "poor_pages": r.poor_pages(),
                                "inv_shows": foreign.iter().map(|p| p.shows.invisible).sum::<usize>(),
                                "vis_shows": foreign.iter().map(|p| p.shows.visible).sum::<usize>(),
                                "hid_shows": foreign.iter().map(|p| p.shows.hidden).sum::<usize>(),
                                "foreign_no_invisible": foreign.iter().filter(|p| p.shows.invisible == 0).count(),
                                "foreign_no_hidden": foreign.iter().filter(|p| p.shows.invisible + p.shows.hidden == 0).count(),
                                "quality": r.quality.map(|q| json!({"pages": q.pages, "en": q.en_rate(), "ja": q.ja_rate(), "japanese": q.japanese(), "poor": q.poor()})),
                                "findings": r.findings(),
                                "scope": r.suggested_scope().map(|s| format!("{s:?}")),
                                "ms": t.elapsed().as_millis() as u64,
                            })
                        }
                        Err(e) => json!({"path": path, "error": e}),
                    };
                    let mut o = out.lock().unwrap();
                    let _ = writeln!(o, "{line}");
                    let _ = o.flush();
                }
            })
        })
        .collect();
    for h in handles {
        let _ = h.join();
    }
}
