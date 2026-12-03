//! Page content streams: finding and removing hidden text.
//!
//! Another program's OCR leaves its text on a scanned page where it cannot be seen:
//! - as invisible text (text rendering mode 3) over the page image, the common way;
//! - painted fully transparent through a graphics state (`ca 0`), as HathiTrust does;
//! - painted before the page image, which then covers it, as some publishers do.
//!
//! Before our own OCR text takes its place (`Document::write_searchable_pdf`), that text
//! is taken out of the content stream, so that search, copy and text extraction
//! elsewhere do not find both. Only the operators that show hidden text go; every
//! other byte of the stream stays. The caller checks that the page still draws the
//! same (removing a `Tj` also drops its advance, which can move later text of the same
//! text object). Text in form XObjects is not touched.

use std::collections::{HashMap, HashSet};

/// Text-showing operators (`Tj`, `TJ`, `'`, `"`) of a content stream.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TextShows {
    /// Showing invisible text (mode 3).
    pub invisible: usize,
    /// Showing text that is painted but cannot be seen: fully transparent, or covered by
    /// a page image drawn later.
    pub hidden: usize,
    /// Showing text in any other way.
    pub visible: usize,
}

/// Text-showing operators taken out of a content stream, by why they were hidden.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Removed {
    pub invisible: usize,
    pub transparent: usize,
    pub covered: usize,
}

impl Removed {
    pub fn total(&self) -> usize {
        self.invisible + self.transparent + self.covered
    }
}

/// Which hidden text [`strip_hidden_text`] takes out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hidden {
    /// Invisible text (mode 3) only.
    Invisible,
    /// Also fully transparent text and text covered by a page image.
    All,
}

/// What a page's resources say about the names its content stream uses.
#[derive(Clone, Debug, Default)]
pub struct PageResources {
    /// Graphics state parameter dictionaries (operand of `gs`) by name, without the
    /// slash: their fill alpha (`ca`) and stroke alpha (`CA`) where they set them.
    pub ext_gstates: HashMap<Vec<u8>, (Option<f32>, Option<f32>)>,
    /// Names of image XObjects, without the slash.
    pub images: HashSet<Vec<u8>>,
    /// Area of the page's media box, in default user space units.
    pub page_area: f32,
}

/// An image drawn over at least this share of the page covers the text drawn before it
/// (checked by the caller against the rendered page).
const COVERING_IMAGE: f32 = 0.5;

/// A page's content: its content streams joined by newlines (a page may split its
/// content across several streams, only between tokens).
pub fn page_contents(page: &mupdf::pdf::PdfObject) -> Result<Vec<u8>, mupdf::Error> {
    let mut out = Vec::new();
    let Some(c) = page.get_dict("Contents")? else { return Ok(out) };
    let resolved = c.resolve()?.unwrap_or(c.try_clone()?);
    if resolved.is_array()? {
        for i in 0..resolved.len()? as i32 {
            if let Some(s) = resolved.get_array(i)? {
                out.extend(s.read_stream()?);
                out.push(b'\n');
            }
        }
    } else {
        out.extend(c.read_stream()?);
    }
    Ok(out)
}

/// The graphics states, images and size of a page (resources inherited from the page
/// tree included). Missing or broken entries are left out.
pub fn page_resources(page: &mupdf::pdf::PdfObject) -> PageResources {
    use mupdf::pdf::PdfObject;
    fn res(o: Option<PdfObject>) -> Option<PdfObject> {
        let o = o?;
        o.resolve().ok()?.or(Some(o))
    }
    let mut out = PageResources::default();
    if let Some(mb) = res(page.get_dict_inheritable("MediaBox").ok().flatten()) {
        let v: Vec<f32> = (0..4).filter_map(|i| mb.get_array(i).ok().flatten().and_then(|x| x.as_float().ok())).collect();
        if v.len() == 4 {
            out.page_area = ((v[2] - v[0]) * (v[3] - v[1])).abs();
        }
    }
    let Some(r) = res(page.get_dict_inheritable("Resources").ok().flatten()) else { return out };
    if let Some(gs) = res(r.get_dict("ExtGState").ok().flatten())
        && let Ok(it) = gs.dict_iter()
    {
        for (k, v) in it.flatten() {
            let (Ok(name), Some(v)) = (k.as_name(), res(Some(v))) else { continue };
            let alpha = |key: &str| v.get_dict(key).ok().flatten().and_then(|a| a.as_float().ok());
            out.ext_gstates.insert(name, (alpha("ca"), alpha("CA")));
        }
    }
    if let Some(xo) = res(r.get_dict("XObject").ok().flatten())
        && let Ok(it) = xo.dict_iter()
    {
        for (k, v) in it.flatten() {
            let (Ok(name), Some(v)) = (k.as_name(), res(Some(v))) else { continue };
            if v.get_dict("Subtype").ok().flatten().and_then(|s| s.as_name().ok()).as_deref() == Some(b"Image") {
                out.images.insert(name);
            }
        }
    }
    out
}

fn is_ws(b: u8) -> bool {
    matches!(b, 0 | 9 | 10 | 12 | 13 | 32)
}

fn is_delim(b: u8) -> bool {
    matches!(b, b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%')
}

struct Lexer<'a> {
    s: &'a [u8],
    pos: usize,
}

impl Lexer<'_> {
    fn skip_ws(&mut self) {
        let s = self.s;
        loop {
            while self.pos < s.len() && is_ws(s[self.pos]) {
                self.pos += 1;
            }
            if self.pos < s.len() && s[self.pos] == b'%' {
                while self.pos < s.len() && !matches!(s[self.pos], b'\n' | b'\r') {
                    self.pos += 1;
                }
            } else {
                return;
            }
        }
    }

    fn regular(&mut self) {
        let start = self.pos;
        while self.pos < self.s.len() && !is_ws(self.s[self.pos]) && !is_delim(self.s[self.pos]) {
            self.pos += 1;
        }
        if self.pos == start {
            self.pos += 1;
        }
    }

    /// One operand at `pos` (not at whitespace), arrays and dictionaries whole.
    fn value(&mut self) {
        let s = self.s;
        match s[self.pos] {
            b'(' => {
                let mut depth = 0usize;
                while self.pos < s.len() {
                    match s[self.pos] {
                        b'\\' => self.pos += 1,
                        b'(' => depth += 1,
                        b')' => {
                            depth -= 1;
                            if depth == 0 {
                                self.pos += 1;
                                return;
                            }
                        }
                        _ => {}
                    }
                    self.pos += 1;
                }
                self.pos = s.len();
            }
            b'<' if s.get(self.pos + 1) == Some(&b'<') => {
                self.pos += 2;
                loop {
                    self.skip_ws();
                    if self.pos >= s.len() {
                        return;
                    }
                    if s[self.pos] == b'>' && s.get(self.pos + 1) == Some(&b'>') {
                        self.pos += 2;
                        return;
                    }
                    self.value();
                }
            }
            b'<' => {
                while self.pos < s.len() && s[self.pos] != b'>' {
                    self.pos += 1;
                }
                self.pos = (self.pos + 1).min(s.len());
            }
            b'[' => {
                self.pos += 1;
                loop {
                    self.skip_ws();
                    if self.pos >= s.len() {
                        return;
                    }
                    if s[self.pos] == b']' {
                        self.pos += 1;
                        return;
                    }
                    self.value();
                }
            }
            b'/' => {
                self.pos += 1;
                while self.pos < s.len() && !is_ws(s[self.pos]) && !is_delim(s[self.pos]) {
                    self.pos += 1;
                }
            }
            b')' | b'>' | b']' | b'{' | b'}' => self.pos += 1,
            _ => self.regular(),
        }
    }

    /// Past the data of an inline image (`pos` just after `ID`) and its `EI`.
    fn skip_inline_image(&mut self) {
        let s = self.s;
        let mut i = self.pos + 1;
        while i + 1 < s.len() {
            if s[i] == b'E' && s[i + 1] == b'I' && is_ws(s[i - 1]) && (i + 2 == s.len() || is_ws(s[i + 2]) || is_delim(s[i + 2])) {
                self.pos = i + 2;
                return;
            }
            i += 1;
        }
        self.pos = s.len();
    }
}

fn is_operand_word(t: &[u8]) -> bool {
    matches!(t.first(), Some(b'+' | b'-' | b'.' | b'0'..=b'9')) || matches!(t, b"true" | b"false" | b"null")
}

/// Call `f(operator, operands, run_start, end)` for each operator, where the operands are
/// byte ranges and `run_start..end` covers the operator with its operands and the white
/// space before them (from the end of the previous operator).
fn walk(s: &[u8], mut f: impl FnMut(&[u8], &[(usize, usize)], usize, usize)) {
    let mut lx = Lexer { s, pos: 0 };
    let mut operands: Vec<(usize, usize)> = Vec::new();
    let mut run_start = 0;
    loop {
        lx.skip_ws();
        if lx.pos >= s.len() {
            return;
        }
        let start = lx.pos;
        if is_delim(s[start]) {
            lx.value();
            operands.push((start, lx.pos));
            continue;
        }
        lx.regular();
        let tok = &s[start..lx.pos];
        if is_operand_word(tok) {
            operands.push((start, lx.pos));
            continue;
        }
        if tok == b"ID" {
            lx.skip_inline_image();
        }
        f(tok, &operands, run_start, lx.pos);
        operands.clear();
        run_start = lx.pos;
    }
}

/// The parts of the graphics state that decide whether text can be seen.
#[derive(Clone, Copy)]
struct GState {
    /// Text rendering mode.
    mode: i32,
    fill_alpha: f32,
    stroke_alpha: f32,
    /// Current transformation matrix `[a b c d e f]`.
    ctm: [f32; 6],
}

impl Default for GState {
    fn default() -> Self {
        GState { mode: 0, fill_alpha: 1.0, stroke_alpha: 1.0, ctm: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0] }
    }
}

impl GState {
    /// Painted text that leaves no mark: modes 0 to 2 at zero alpha. (Modes 4 to 7
    /// also add the text to the clipping path, so their text always matters.)
    fn transparent(&self) -> bool {
        match self.mode {
            0 => self.fill_alpha <= 0.0,
            1 => self.stroke_alpha <= 0.0,
            2 => self.fill_alpha <= 0.0 && self.stroke_alpha <= 0.0,
            _ => false,
        }
    }

    fn paints(&self) -> bool {
        (0..=2).contains(&self.mode)
    }
}

/// The graphics state through `q`/`Q`, `Tr`, `gs` and `cm`.
#[derive(Default)]
struct Tracker {
    g: GState,
    saved: Vec<GState>,
}

fn number(s: &[u8], (a, b): (usize, usize)) -> Option<f32> {
    std::str::from_utf8(&s[a..b]).ok()?.parse().ok()
}

fn name(s: &[u8], (a, b): (usize, usize)) -> &[u8] {
    s[a..b].strip_prefix(b"/").unwrap_or(&s[a..b])
}

impl Tracker {
    fn op(&mut self, s: &[u8], op: &[u8], operands: &[(usize, usize)], res: &PageResources) {
        match op {
            b"q" => self.saved.push(self.g),
            b"Q" => self.g = self.saved.pop().unwrap_or(self.g),
            b"Tr" => {
                if let Some(v) = operands.last().and_then(|&o| number(s, o)) {
                    self.g.mode = v.round() as i32;
                }
            }
            b"gs" => {
                if let Some(&o) = operands.last()
                    && let Some(&(ca, sa)) = res.ext_gstates.get(name(s, o))
                {
                    self.g.fill_alpha = ca.unwrap_or(self.g.fill_alpha);
                    self.g.stroke_alpha = sa.unwrap_or(self.g.stroke_alpha);
                }
            }
            b"cm" if operands.len() >= 6 => {
                let v: Vec<f32> = operands[operands.len() - 6..].iter().filter_map(|&o| number(s, o)).collect();
                if let [a, b, c, d, e, f] = v[..] {
                    let m = self.g.ctm;
                    self.g.ctm = [a * m[0] + b * m[2], a * m[1] + b * m[3], c * m[0] + d * m[2], c * m[1] + d * m[3], e * m[0] + f * m[2] + m[4], e * m[1] + f * m[3] + m[5]];
                }
            }
            _ => {}
        }
    }

    /// Area of the unit square under the current matrix (an image drawn now).
    fn unit_area(&self) -> f32 {
        let m = self.g.ctm;
        (m[0] * m[3] - m[1] * m[2]).abs()
    }
}

fn shows_text(op: &[u8]) -> bool {
    matches!(op, b"Tj" | b"TJ" | b"'" | b"\"")
}

/// End of the last image drawn over much of the page, or 0 without one: text painted
/// before it is (in all likelihood) covered by it.
fn covering_image_end(s: &[u8], res: &PageResources) -> usize {
    let mut t = Tracker::default();
    let mut end = 0;
    walk(s, |op, operands, _, e| {
        if op == b"Do"
            && let Some(&o) = operands.last()
            && res.images.contains(name(s, o))
            && res.page_area > 0.0
            && t.unit_area() >= COVERING_IMAGE * res.page_area
        {
            end = e;
        }
        t.op(s, op, operands, res);
    });
    end
}

/// Why text shown now cannot be seen, if it cannot.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Why {
    Invisible,
    Transparent,
    Covered,
}

fn hidden_why(g: &GState, end: usize, cover_end: usize) -> Option<Why> {
    if g.mode == 3 {
        Some(Why::Invisible)
    } else if g.transparent() {
        Some(Why::Transparent)
    } else if g.paints() && end <= cover_end {
        Some(Why::Covered)
    } else {
        None
    }
}

/// Count the text-showing operators of a content stream by whether they can be seen.
pub fn text_shows(content: &[u8], res: &PageResources) -> TextShows {
    let cover_end = covering_image_end(content, res);
    let mut t = Tracker::default();
    let mut out = TextShows::default();
    walk(content, |op, operands, _, end| {
        if shows_text(op) {
            match hidden_why(&t.g, end, cover_end) {
                Some(Why::Invisible) => out.invisible += 1,
                Some(_) => out.hidden += 1,
                None => out.visible += 1,
            }
        }
        t.op(content, op, operands, res);
    });
    out
}

/// The content stream without the operators that show hidden text (`which`), and how
/// many were removed. `'` and `"` leave their move to the next line (`T*`, with the
/// spacing `"` sets), so later text of the same text object stays on its line.
pub fn strip_hidden_text(content: &[u8], res: &PageResources, which: Hidden) -> (Vec<u8>, Removed) {
    let cover_end = if which == Hidden::All { covering_image_end(content, res) } else { 0 };
    let mut t = Tracker::default();
    let mut out = Vec::with_capacity(content.len());
    let mut copied = 0;
    let mut removed = Removed::default();
    walk(content, |op, operands, run_start, end| {
        let why = if shows_text(op) { hidden_why(&t.g, end, cover_end) } else { None };
        let why = why.filter(|w| which == Hidden::All || *w == Why::Invisible);
        if let Some(why) = why {
            out.extend_from_slice(&content[copied..run_start]);
            match op {
                b"'" => out.extend_from_slice(b"\nT*"),
                b"\"" if operands.len() >= 3 => {
                    let (aw, ac) = (operands[operands.len() - 3], operands[operands.len() - 2]);
                    out.push(b'\n');
                    out.extend_from_slice(&content[aw.0..aw.1]);
                    out.extend_from_slice(b" Tw ");
                    out.extend_from_slice(&content[ac.0..ac.1]);
                    out.extend_from_slice(b" Tc T*");
                }
                _ => {}
            }
            copied = end;
            match why {
                Why::Invisible => removed.invisible += 1,
                Why::Transparent => removed.transparent += 1,
                Why::Covered => removed.covered += 1,
            }
        }
        t.op(content, op, operands, res);
    });
    out.extend_from_slice(&content[copied..]);
    (out, removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strip_with(s: &str, res: &PageResources, which: Hidden) -> (String, Removed) {
        let (b, n) = strip_hidden_text(s.as_bytes(), res, which);
        (String::from_utf8(b).unwrap(), n)
    }

    fn strip(s: &str) -> (String, usize) {
        let (s, n) = strip_with(s, &PageResources::default(), Hidden::All);
        (s, n.total())
    }

    fn shows(s: &[u8]) -> TextShows {
        text_shows(s, &PageResources::default())
    }

    #[test]
    fn removes_only_invisible_text() {
        let (s, n) = strip("q 100 0 0 200 0 0 cm /Im0 Do Q\nBT 3 Tr /F1 12 Tf 1 0 0 1 10 10 Tm (abc) Tj [(d) 120 (e)] TJ ET\nBT 0 Tr (seen) Tj ET");
        assert_eq!(n, 2);
        assert_eq!(s, "q 100 0 0 200 0 0 cm /Im0 Do Q\nBT 3 Tr /F1 12 Tf 1 0 0 1 10 10 Tm ET\nBT 0 Tr (seen) Tj ET");
        assert_eq!(shows(s.as_bytes()), TextShows { invisible: 0, hidden: 0, visible: 1 });
    }

    #[test]
    fn mode_follows_the_graphics_state() {
        // Tr is part of the graphics state: saved by q, restored by Q, kept across BT/ET.
        let src = "3 Tr q 0 Tr BT (a) Tj ET Q BT (b) Tj ET BT (c) Tj ET";
        assert_eq!(shows(src.as_bytes()), TextShows { invisible: 2, hidden: 0, visible: 1 });
        assert_eq!(strip(src), ("3 Tr q 0 Tr BT (a) Tj ET Q BT ET BT ET".to_string(), 2));
    }

    #[test]
    fn strings_arrays_and_dictionaries_are_single_operands() {
        let src = r"BT 3 Tr (a\) Tj ( nested (paren) ) Tj) Tj <48 65> Tj [(x) -250 <79>] TJ ET /Span <</ActualText (Tj) /MCID 3>> BDC EMC";
        let (s, n) = strip(src);
        assert_eq!(n, 3);
        assert_eq!(s, "BT 3 Tr ET /Span <</ActualText (Tj) /MCID 3>> BDC EMC");
    }

    #[test]
    fn quote_operators_keep_their_line_move() {
        let (s, n) = strip("BT 3 Tr 14 TL (one) Tj (two) ' 1 2 (three) \" 0 Tr (four) ' ET");
        assert_eq!(n, 3);
        assert_eq!(s, "BT 3 Tr 14 TL\nT*\n1 Tw 2 Tc T* 0 Tr (four) ' ET");
    }

    #[test]
    fn inline_image_data_is_skipped() {
        // The image data holds bytes that look like operators.
        let src = b"3 Tr BI /W 4 /H 1 /BPC 8 /CS /G ID \x00(a) Tj\xff EI\nBT (b) Tj ET";
        assert_eq!(shows(src), TextShows { invisible: 1, hidden: 0, visible: 0 });
        let (out, n) = strip_hidden_text(src, &PageResources::default(), Hidden::All);
        assert_eq!(n.total(), 1);
        assert_eq!(out, b"3 Tr BI /W 4 /H 1 /BPC 8 /CS /G ID \x00(a) Tj\xff EI\nBT ET");
    }

    #[test]
    fn comments_and_untouched_streams() {
        let src = "% (x) Tj\nBT /F1 9 Tf (y) Tj ET";
        assert_eq!(strip(src), (src.to_string(), 0));
        assert_eq!(shows(src.as_bytes()), TextShows { invisible: 0, hidden: 0, visible: 1 });
    }

    fn res() -> PageResources {
        let mut r = PageResources { page_area: 600.0 * 800.0, ..Default::default() };
        r.ext_gstates.insert(b"Clear".to_vec(), (Some(0.0), None));
        r.ext_gstates.insert(b"Half".to_vec(), (Some(0.5), Some(0.5)));
        r.ext_gstates.insert(b"Other".to_vec(), (None, None));
        r.images.insert(b"Im0".to_vec());
        r.images.insert(b"Logo".to_vec());
        r
    }

    #[test]
    fn transparent_text_goes_with_all_hidden() {
        // HathiTrust: the OCR text after the page image, painted at fill alpha 0.
        let src = "q 600 0 0 800 0 0 cm /Im0 Do Q q BT /Clear gs (ocr) Tj /Other gs (still) Tj /Half gs (seen) Tj ET Q BT (seen too) Tj ET";
        let r = res();
        assert_eq!(text_shows(src.as_bytes(), &r), TextShows { invisible: 0, hidden: 2, visible: 2 });
        let (s, n) = strip_with(src, &r, Hidden::All);
        assert_eq!(n, Removed { invisible: 0, transparent: 2, covered: 0 });
        assert_eq!(s, "q 600 0 0 800 0 0 cm /Im0 Do Q q BT /Clear gs /Other gs /Half gs (seen) Tj ET Q BT (seen too) Tj ET");
        assert_eq!(strip_with(src, &r, Hidden::Invisible), (src.to_string(), Removed::default()));
    }

    #[test]
    fn text_under_a_later_page_image_is_covered() {
        // A publisher's scan: OCR text first, the page image over it, then a visible stamp.
        // The matrix of the image is set in two steps; a small logo covers nothing.
        let src = "BT /F1 9 Tf (under) Tj 7 Tr (clip) Tj ET q 2 0 0 2 0 0 cm 300 0 0 400 0 0 cm /Im0 Do Q q 10 0 0 10 0 0 cm /Logo Do Q BT (stamp) Tj ET";
        let r = res();
        assert_eq!(text_shows(src.as_bytes(), &r), TextShows { invisible: 0, hidden: 1, visible: 2 });
        let (s, n) = strip_with(src, &r, Hidden::All);
        assert_eq!(n, Removed { invisible: 0, transparent: 0, covered: 1 });
        assert!(s.starts_with("BT /F1 9 Tf 7 Tr (clip) Tj ET") && s.ends_with("BT (stamp) Tj ET"));
        // An image of a quarter of the page covers nothing.
        let small = "BT (a) Tj ET q 300 0 0 400 0 0 cm /Im0 Do Q";
        assert_eq!(text_shows(small.as_bytes(), &r).hidden, 0);
        // Nor does a form XObject, whose content is unknown here.
        let form = "BT (a) Tj ET q 600 0 0 800 0 0 cm /Fm0 Do Q";
        assert_eq!(text_shows(form.as_bytes(), &r).hidden, 0);
    }
}
