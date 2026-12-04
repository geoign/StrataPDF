//! Where text leaves the reflow (a diagnostic, off unless asked for).
//!
//! `STRATA_DEBUG_DROPS=<file>`: every line or unit that the pipeline drops (running
//! heads, page numbers, figure labels, junk glyphs, whole pages shown as images...)
//! and every unit folded into something that does not show its words as text (a
//! figure's image, a formula, a table's rows) is appended to the file, one JSON object
//! per line: `doc`, `page` (1-based), `reason`, `note` (when there is one), `bbox`
//! (page space, points), `chars` (characters other than white space) and `text`.
//! A document's entries are written at once when its reflow is done, so several
//! conversions can append to one file.
//!
//! Reasons. Lines left out of a page's units: `running-head`, `page-number`,
//! `side-page-number`, `vertical-margin` (margin text of vertical pages),
//! `layout-page-header-footer` (the layout model's class), `rotated-text`, `ruby`,
//! `invisible` (characters below the visible size), `ocr-running-head`. Units:
//! `line-numbers`, `figure-label`, `figure-text` (lettering inside a picture),
//! `inside-figure`, `number-joined-to-heading` (kept, in the heading), `junk-glyphs`,
//! `ocr-figure-lettering`, `ocr-panel-labels`, `caption-of-failed-crop`. Pages:
//! `cover-sheet`, `page-image` (the page's text, shown as an image), `not-extracted`
//! (MuPDF failed or ran past the time limit). Nodes emptied after layout: `page-number`,
//! `kicker`. Folded: `formula` (note `latex` or `image`), `table` (note `rows`).
//!
//! `STRATA_DEBUG_UNITS=<page>` also lists that page's entries on stderr.
//!
//! Nothing is recorded, and the output does not change, when neither is set.

use std::cell::RefCell;
use std::io::Write;

use crate::geom::RectF;
use crate::rich::RichLine;

use super::Unit;

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Entry {
    pub page: u32,
    pub reason: &'static str,
    pub note: String,
    pub bbox: RectF,
    pub text: String,
}

thread_local! {
    static LOG: RefCell<Option<Vec<Entry>>> = const { RefCell::new(None) };
}

/// Starts recording on this thread when one of the variables is set.
pub(super) fn start() {
    enable(std::env::var_os("STRATA_DEBUG_DROPS").is_some() || std::env::var_os("STRATA_DEBUG_UNITS").is_some());
}

fn enable(on: bool) {
    LOG.with(|l| *l.borrow_mut() = on.then(Vec::new));
}

/// Whether entries are being recorded.
pub(super) fn on() -> bool {
    LOG.with(|l| l.borrow().is_some())
}

/// Records an entry; `text` is only called when recording.
pub(super) fn record(page: u32, reason: &'static str, note: &str, bbox: RectF, text: impl FnOnce() -> String) {
    LOG.with(|l| {
        if let Some(v) = l.borrow_mut().as_mut() {
            v.push(Entry { page, reason, note: note.to_string(), bbox, text: text() });
        }
    });
}

/// The number of entries so far, for [`truncate`].
pub(super) fn mark() -> usize {
    LOG.with(|l| l.borrow().as_ref().map_or(0, Vec::len))
}

/// Forgets the entries recorded since `mark` (a page that one entry stands for).
pub(super) fn truncate(mark: usize) {
    LOG.with(|l| {
        if let Some(v) = l.borrow_mut().as_mut() {
            v.truncate(mark);
        }
    });
}

/// A line left out.
pub(super) fn line(page: u32, reason: &'static str, l: &RichLine) {
    record(page, reason, "", l.bbox, || l.text());
}

/// A unit left out or folded into something else.
pub(super) fn unit(page: u32, reason: &'static str, note: &str, u: &Unit) {
    record(page, reason, note, u.bbox, || u.text());
}

/// A node of the document emptied after the pages were laid out; `anchor` is its page
/// and top (the box is that point).
pub(super) fn node(anchor: Option<(u32, f32)>, reason: &'static str, text: &str) {
    let (page, y) = anchor.unwrap_or((0, 0.0));
    record(page, reason, "", RectF { x0: 0.0, y0: y, x1: 0.0, y1: y }, || text.to_string());
}

/// Stops recording and returns the entries, by page (in the order met within a page).
fn take() -> Vec<Entry> {
    let mut v = LOG.with(|l| l.borrow_mut().take()).unwrap_or_default();
    v.sort_by_key(|e| e.page);
    v
}

fn json_lines(doc: &str, entries: &[Entry]) -> String {
    let mut s = String::new();
    for e in entries {
        let mut o = serde_json::json!({
            "doc": doc,
            "page": e.page + 1,
            "reason": e.reason,
            "bbox": [e.bbox.x0.round(), e.bbox.y0.round(), e.bbox.x1.round(), e.bbox.y1.round()],
            "chars": e.text.chars().filter(|c| !c.is_whitespace()).count(),
            "text": e.text,
        });
        if !e.note.is_empty() {
            o["note"] = serde_json::Value::from(e.note.as_str());
        }
        s.push_str(&o.to_string());
        s.push('\n');
    }
    s
}

/// Stops recording and writes the entries where the variables ask (see the module docs).
pub(super) fn finish(doc: &str) {
    if !on() {
        return;
    }
    let entries = take();
    if let Some(path) = std::env::var_os("STRATA_DEBUG_DROPS") {
        let out = json_lines(doc, &entries);
        let res = std::fs::OpenOptions::new().create(true).append(true).open(&path).and_then(|mut f| f.write_all(out.as_bytes()));
        if let Err(e) = res {
            log::warn!("STRATA_DEBUG_DROPS: cannot write {}: {e}", std::path::Path::new(&path).display());
        }
    }
    if let Some(page) = std::env::var("STRATA_DEBUG_UNITS").ok().and_then(|v| v.parse::<u32>().ok()) {
        for e in entries.iter().filter(|e| e.page + 1 == page) {
            let note = if e.note.is_empty() { String::new() } else { format!(" ({})", e.note) };
            eprintln!("dropped: {}{note} [{:.0},{:.0},{:.0},{:.0}] | {}", e.reason, e.bbox.x0, e.bbox.y0, e.bbox.x1, e.bbox.y1, e.text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x0: f32, y0: f32, x1: f32, y1: f32) -> RectF {
        RectF { x0, y0, x1, y1 }
    }

    #[test]
    fn nothing_is_recorded_unless_started() {
        enable(false);
        let mut called = false;
        record(0, "running-head", "", r(0.0, 0.0, 10.0, 10.0), || {
            called = true;
            "Journal of Things".into()
        });
        assert!(!on());
        assert!(!called, "the text is not even made");
        assert!(take().is_empty());
    }

    #[test]
    fn entries_come_out_by_page_as_json_lines() {
        enable(true);
        record(2, "page-number", "", r(290.0, 800.0, 305.0, 810.0), || "12".into());
        record(0, "running-head", "", r(50.0, 20.0, 300.0, 30.0), || "A \"quoted\" head".into());
        record(2, "formula", "image", r(60.0, 100.0, 200.0, 120.0), || "x = y + 1".into());
        let entries = take();
        assert!(!on(), "taking the entries stops the recording");
        assert_eq!(entries.iter().map(|e| (e.page, e.reason)).collect::<Vec<_>>(), [(0, "running-head"), (2, "page-number"), (2, "formula")]);
        let out = json_lines("doc.pdf", &entries);
        let lines: Vec<serde_json::Value> = out.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0]["page"], 1);
        assert_eq!(lines[0]["text"], "A \"quoted\" head");
        assert_eq!(lines[0]["chars"], 13);
        assert!(lines[0].get("note").is_none());
        assert_eq!(lines[2]["note"], "image");
        assert_eq!(lines[2]["bbox"], serde_json::json!([60.0, 100.0, 200.0, 120.0]));
        assert_eq!(lines[1]["doc"], "doc.pdf");
    }
}
