//! Table extraction from a user-selected region: text segments (from the text
//! layer or OCR) are grouped into rows, columns come from ruling lines or from
//! empty vertical bands, and the result is checked for structural problems.

use std::sync::Arc;

use crossbeam_channel::{Receiver, bounded};

use crate::doc::{Document, Engine, open_engine};
use crate::geom::RectF;
use crate::rich::{RichBlock, RichLine, RichPage, reflow_flags};

/// A run of text on one line, separated from its neighbours by a wide gap.
#[derive(Clone, Debug)]
pub struct Seg {
    pub rect: RectF,
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableSource {
    TextLayer,
    Ocr,
}

#[derive(Clone, Debug)]
pub struct TableResult {
    pub rows: Vec<Vec<String>>,
    /// Problems found; the table should be reviewed when non-empty.
    pub issues: Vec<String>,
    pub source: TableSource,
}

impl TableResult {
    pub fn cols(&self) -> usize {
        self.rows.iter().map(Vec::len).max().unwrap_or(0)
    }

    pub fn to_delimited(&self, sep: char) -> String {
        let mut out = String::new();
        let n = self.cols();
        for r in &self.rows {
            for c in 0..n {
                if c > 0 {
                    out.push(sep);
                }
                let v = r.get(c).map(String::as_str).unwrap_or("");
                if v.contains([sep, '"', '\n', '\r']) {
                    out.push('"');
                    out.push_str(&v.replace('"', "\"\""));
                    out.push('"');
                } else {
                    out.push_str(v);
                }
            }
            out.push_str("\r\n");
        }
        out
    }

    pub fn to_csv(&self) -> String {
        self.to_delimited(',')
    }

    pub fn to_tsv(&self) -> String {
        self.to_delimited('\t')
    }
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32, 0x3000..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xFF00..=0xFFEF)
}

fn join_text(a: &str, b: &str) -> String {
    if a.is_empty() {
        return b.to_string();
    }
    let tight = a.chars().last().is_some_and(is_cjk) || b.chars().next().is_some_and(is_cjk);
    if tight { format!("{a}{b}") } else { format!("{a} {b}") }
}

fn looks_numeric(s: &str) -> bool {
    let t: String = s.chars().filter(|c| !matches!(c, ',' | ' ' | '%' | '±' | '+' | '−' | '-' | '(' | ')' | '*' | '~' | '<' | '>')).collect();
    !t.is_empty() && t.chars().all(|c| c.is_ascii_digit() || c == '.' || c == 'e' || c == 'E' || c == '×')
}

/// A cell of data: a number, or a dash or "n.d." standing for one.
fn data_like(s: &str) -> bool {
    looks_numeric(s) || matches!(s.trim(), "-" | "–" | "—" | "−" | "n.d." | "n.d" | "nd" | "n/a" | "n.a." | "bdl" | "b.d.l." | "…" | "...")
}

/// Whether a segment joined to a cell's text makes two numbers side by side in one
/// cell ("7.9 8.0", "~7 0.5"): a column boundary between them was missed.
fn numbers_side_by_side(cell: &str, seg: &str) -> bool {
    let ends_number = cell.trim_end().chars().last().is_some_and(|c| c.is_ascii_digit());
    let mut it = seg.trim_start().chars();
    let starts_number = match it.next() {
        Some(c) if c.is_ascii_digit() => true,
        Some('-' | '−' | '+' | '~' | '<' | '>' | '(' | '.') => it.next().is_some_and(|c| c.is_ascii_digit()),
        _ => false,
    };
    ends_number && starts_number
}

/// Column boundaries (x positions between columns): the vertical ruling lines that
/// span most of the table, and the gutters between the text that hold no such line (a
/// table may rule only some of its columns: after the first one, or between groups).
fn column_cuts(rows: &[Vec<&Seg>], region: RectF, rulings: &[RectF]) -> Vec<f32> {
    let mut vx: Vec<f32> = rulings
        .iter()
        .filter(|r| r.width() < 2.5 && r.height() > region.height() * 0.5)
        .map(|r| (r.x0 + r.x1) * 0.5)
        .filter(|x| *x > region.x0 + 3.0 && *x < region.x1 - 3.0)
        .collect();
    vx.sort_by(f32::total_cmp);
    vx.dedup_by(|a, b| (*a - *b).abs() < 3.0);
    // A gutter with a ruling in it (or at its edge, where a letter's box reaches over
    // the line) is that ruling's cut.
    let unruled: Vec<f32> = gutters(rows, region).into_iter().filter(|&(a, b)| !vx.iter().any(|x| *x > a - 3.0 && *x < b + 3.0)).map(|(a, b)| (a + b) * 0.5).collect();
    // The others are cuts too, unless most of the ruled cells hold none: a table that
    // rules most of its columns apart rules all of them, and a gap there without a
    // ruling lies inside a cell (a value and its unit set apart). (The ruled cells: the
    // spans between the rulings that have text on both sides.)
    let (lo, hi) = rows.iter().flatten().fold((f32::MAX, f32::MIN), |(lo, hi), s| (lo.min(s.rect.x0), hi.max(s.rect.x1)));
    let inner: Vec<f32> = vx.iter().copied().filter(|x| *x > lo && *x < hi).collect();
    let split = (0..=inner.len()).filter(|&k| unruled.iter().any(|g| (k == 0 || *g > inner[k - 1]) && (k == inner.len() || *g < inner[k]))).count();
    let mut cuts = vx;
    if split * 2 >= inner.len() + 1 {
        cuts.extend(unruled);
        cuts.sort_by(f32::total_cmp);
    }
    cuts
}

/// The gutters between columns (x ranges, left to right).
fn gutters(rows: &[Vec<&Seg>], region: RectF) -> Vec<(f32, f32)> {
    // x ranges covered by text in few rows are gutters. Spanning
    // cells (headers) cover gutters in one or two rows only, so a small share
    // of rows is tolerated.
    // (A row of one segment wider than half the table, a title or a note under
    // it, says nothing about the gutters: notes of several lines would hide them.)
    let wide_alone = |r: &&Vec<&Seg>| r.len() == 1 && r[0].rect.width() > region.width() * 0.5;
    let kept: Vec<&Vec<&Seg>> = rows.iter().filter(|r| !wide_alone(r)).collect();
    let rows: Vec<&Vec<&Seg>> = if kept.len() >= 2 { kept } else { rows.iter().collect() };
    let x0 = region.x0.floor() as i32;
    let x1 = region.x1.ceil() as i32;
    let w = (x1 - x0).max(1) as usize;
    let mut cover = vec![0usize; w];
    for r in &rows {
        let mut row_cover = vec![false; w];
        for s in r.iter() {
            let a = ((s.rect.x0 - x0 as f32).floor().max(0.0) as usize).min(w - 1);
            let b = ((s.rect.x1 - x0 as f32).ceil().max(0.0) as usize).min(w);
            for c in &mut row_cover[a..b] {
                *c = true;
            }
        }
        for (i, c) in row_cover.iter().enumerate() {
            cover[i] += *c as usize;
        }
    }
    // Header rows often span several columns (grouped headings).
    let allowed = if rows.len() >= 3 { ((rows.len() as f32 * 0.2).floor() as usize).max(1) } else { 0 };
    let mut cuts = Vec::new();
    let mut i = 0;
    // Ignore the margins before the first and after the last text.
    let first = cover.iter().position(|&c| c > allowed).unwrap_or(0);
    let last = cover.iter().rposition(|&c| c > allowed).unwrap_or(w - 1);
    i = i.max(first);
    while i <= last {
        if cover[i] <= allowed {
            let start = i;
            while i <= last && cover[i] <= allowed {
                i += 1;
            }
            // Gutters must be wider than a thin space.
            if i - start >= 3 {
                cuts.push((x0 as f32 + start as f32, x0 as f32 + i as f32));
            }
        } else {
            i += 1;
        }
    }
    cuts
}

/// The structure of a table built from segments, as numbers (the problems that
/// [`TableResult::issues`] words for the user): the reflow checks them before it
/// trusts a grid.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TableStats {
    /// Segments placed in the table.
    pub segs: usize,
    /// Segments that run across a column boundary.
    pub spanning: usize,
    /// Cells that took two or more segments of one line: a column boundary between
    /// them was not found.
    pub crowded: usize,
    /// Of those, the joins that put two numbers side by side.
    pub crowded_numbers: usize,
    /// Lines merged into the row above as the continuation of multi-line cells.
    pub continuations: usize,
    /// Rows (1-based) with fewer filled cells than the others (two or more fewer
    /// than the typical row).
    pub short_rows: Vec<usize>,
    /// Columns (0-based) that are numeric but for some cells, with the count of
    /// those cells.
    pub non_numeric: Vec<(usize, usize)>,
    /// Rows after the first whose first cell is empty.
    pub empty_first: usize,
    /// Rows with two or more filled cells.
    pub multi_cell_rows: usize,
    /// Pairs of adjacent rows, below the first full row, that fill disjoint sets of
    /// columns: one row of the table split in two (cells set half a line apart, or
    /// vertically centred against several lines).
    pub split_rows: usize,
    /// Lines of one segment that lie clear of the x range of all the other text.
    pub stray_lines: usize,
    /// The most crowded cells below the first row whose second segment starts where
    /// a crowded heading's does (a column whose gutter was not found).
    pub missed_column: usize,
    /// Rows in the table (the second lines of wrapped labels counted as rows).
    pub rows: usize,
}

impl TableStats {
    /// Whether the grid is too doubtful to show as a table: mostly rows of one cell
    /// (text set in a box, not a table), numbers that share a cell, many cells that
    /// took two segments, rows split in two, a line from beside the table, or a
    /// column whose gutter was not found.
    pub fn doubtful(&self) -> bool {
        let rows = self.rows.max(1);
        self.multi_cell_rows * 2 < rows
            || self.crowded_numbers >= 2
            || self.crowded * 4 > rows
            || (self.split_rows >= 2 && self.split_rows * 10 >= rows)
            || self.stray_lines > 0
            || self.missed_column >= 2
    }
}

/// Build a table from text segments inside `region`.
pub fn build_table(segs: Vec<Seg>, region: RectF, rulings: &[RectF], source: TableSource) -> TableResult {
    build_grid(segs, region, rulings, source).0
}

/// Whether a line of a table continues the cells of the row above (a multi-line
/// cell) rather than starting a row with an empty first cell: it fills fewer cells
/// than a typical row, close below the row, and only cells that the row has text in;
/// a number (or a dash for one) under a number is a row of its own.
fn continues_row(prev: &[String], r: &[String], typical: usize, gap: f32, h: f32) -> bool {
    let filled = r.iter().filter(|c| !c.is_empty()).count();
    if r.len() < 2 || !r[0].is_empty() || filled >= typical || gap >= h * 0.6 {
        return false;
    }
    r.iter().zip(prev).all(|(t, p)| t.is_empty() || (!p.is_empty() && !(data_like(t) && data_like(p))))
}

/// Whether a line of a table that fills its first cell only continues the first cell of
/// the row above (a label wrapped onto two lines) rather than starting a row (a group's
/// label, a note): the row above fills two or more cells, its first one too, and a
/// number under a number is a row of its own. (The caller checks that the line follows
/// the row more closely than rows follow each other, inside the first column, with no
/// rule between them.)
fn continues_first_cell(prev: &[String], r: &[String]) -> bool {
    let filled = |v: &[String]| v.iter().filter(|c| !c.is_empty()).count();
    r.len() >= 2 && !r[0].is_empty() && filled(r) == 1 && !prev[0].is_empty() && filled(prev) >= 2 && !(data_like(&r[0]) && data_like(&prev[0]))
}

/// [`build_table`] with the numbers behind its issues.
pub(crate) fn build_grid(segs: Vec<Seg>, region: RectF, rulings: &[RectF], source: TableSource) -> (TableResult, TableStats) {
    build_grid_sized(segs, region, rulings, source, None)
}

/// [`build_grid`] for text whose font `size` is known (the median of its characters),
/// which tells rows set evenly apart from the lines of multi-line cells.
pub(crate) fn build_grid_sized(mut segs: Vec<Seg>, region: RectF, rulings: &[RectF], source: TableSource, size: Option<f32>) -> (TableResult, TableStats) {
    let mut issues = Vec::new();
    let mut stats = TableStats::default();
    segs.retain(|s| !s.text.trim().is_empty());
    if segs.is_empty() {
        return (TableResult { rows: Vec::new(), issues: vec!["選択範囲に文字が見つかりませんでした".into()], source }, stats);
    }
    stats.segs = segs.len();
    // Rows: segments whose middles lie close to the middle of the row's tallest
    // segment so far. (Not the overlap with the row's band: the boxes of the lines
    // of a tightly set table overlap, and a band that grows with each segment takes
    // in the next row. The tallest, so that a raised footnote mark that starts a
    // row does not decide it.)
    segs.sort_by(|a, b| ((a.rect.y0 + a.rect.y1) * 0.5).total_cmp(&((b.rect.y0 + b.rect.y1) * 0.5)));
    let mut rows: Vec<(f32, f32, Vec<&Seg>, RectF)> = Vec::new();
    for s in &segs {
        let h = s.rect.height().max(1.0);
        let cy = (s.rect.y0 + s.rect.y1) * 0.5;
        match rows.last_mut() {
            Some((y0, y1, v, tall)) if (cy - (tall.y0 + tall.y1) * 0.5).abs() < h.max(tall.height()) * 0.4 => {
                *y0 = y0.min(s.rect.y0);
                *y1 = y1.max(s.rect.y1);
                v.push(s);
                if s.rect.height() > tall.height() {
                    *tall = s.rect;
                }
            }
            _ => rows.push((s.rect.y0, s.rect.y1, vec![s], s.rect)),
        }
    }
    let row_segs: Vec<Vec<&Seg>> = rows.iter().map(|r| r.2.clone()).collect();
    // A line clear of the x range of all the other rows' text is not the table's (a
    // line of the column beside it, taken into the region).
    stats.stray_lines = (0..row_segs.len())
        .filter(|&i| {
            let [s] = row_segs[i][..] else { return false };
            let others = row_segs.iter().enumerate().filter(|&(k, _)| k != i).flat_map(|(_, r)| r.iter());
            let (lo, hi) = others.fold((f32::MAX, f32::MIN), |(lo, hi), o| (lo.min(o.rect.x0), hi.max(o.rect.x1)));
            lo < hi && (s.rect.x0 > hi || s.rect.x1 < lo)
        })
        .count();
    let cuts = column_cuts(&row_segs, region, rulings);
    let ncol = cuts.len() + 1;
    let col_of = |x: f32| cuts.iter().filter(|c| x > **c).count();

    let mut table: Vec<(f32, f32, Vec<String>)> = Vec::new();
    // Where the segments that crowded a cell start, by row (not after a note's mark).
    let mut crowd_x: Vec<(usize, f32)> = Vec::new();
    for (ri, (y0, y1, v, _)) in rows.iter().enumerate() {
        let mut cells = vec![String::new(); ncol];
        let mut v = v.clone();
        v.sort_by(|a, b| a.rect.x0.total_cmp(&b.rect.x0));
        for s in &v {
            let (a, b) = (col_of(s.rect.x0 + 0.5), col_of(s.rect.x1 - 0.5));
            if a != b {
                stats.spanning += 1;
            }
            // A segment that starts in a column holding a word already but lies
            // mostly in the next one belongs to that one (a heading wider than its
            // column), unless another segment of the line starts there. (After a
            // note's mark, the note stays where it starts.)
            let mid = col_of((s.rect.x0 + s.rect.x1) * 0.5);
            let a = if mid != a && b <= a + 2 && cells[a.min(ncol - 1)].chars().count() >= 2 && !v.iter().any(|o| col_of(o.rect.x0 + 0.5) == mid) {
                mid
            } else {
                a
            };
            let c = &mut cells[a.min(ncol - 1)];
            if !c.is_empty() {
                stats.crowded += 1;
                if numbers_side_by_side(c, &s.text) {
                    stats.crowded_numbers += 1;
                }
                if c.chars().count() > 2 {
                    crowd_x.push((ri, s.rect.x0));
                }
            }
            *c = join_text(c, s.text.trim());
        }
        table.push((*y0, *y1, cells));
    }
    // A heading crowded into the cell before it, with values below it crowded the
    // same way: a column whose gutter was not found (long lines of the column before
    // it run into it).
    stats.missed_column = crowd_x
        .iter()
        .filter(|(r, _)| *r == 0)
        .map(|(_, hx)| crowd_x.iter().filter(|(r, x)| *r > 0 && (x - hx).abs() <= 3.0).count())
        .max()
        .unwrap_or(0);

    // Continuation lines of multi-line cells. (A line continues a row only where it
    // follows the one above as closely as lines of text do, by under 1.6 times the
    // font size: lines set wider apart are rows of their own. Where most lines with
    // an empty first cell are set closer than the rows, it must also follow the line
    // above by less than lines that start a row do.)
    let filled = |r: &Vec<String>| r.iter().filter(|c| !c.is_empty()).count();
    let typical = {
        let mut counts: Vec<usize> = table.iter().map(|r| filled(&r.2)).collect();
        counts.sort_unstable();
        counts.get(counts.len() / 2).copied().unwrap_or(0)
    };
    let pitch: Vec<f32> = std::iter::once(0.0).chain(rows.windows(2).map(|w| (w[1].3.y0 + w[1].3.y1 - w[0].3.y0 - w[0].3.y1) * 0.5)).collect();
    let row_pitch = {
        let upper_quartile = |mut v: Vec<f32>| {
            v.sort_by(f32::total_cmp);
            v.get(v.len() * 3 / 4).copied()
        };
        let starts: Vec<f32> = (1..table.len()).filter(|&i| !table[i].2[0].is_empty()).map(|i| pitch[i]).collect();
        if starts.len() >= 2 { upper_quartile(starts) } else { upper_quartile(pitch[1..].to_vec()) }.unwrap_or(0.0)
    };
    let (candidates, tight) = (1..table.len()).filter(|&i| table[i].2[0].is_empty()).fold((0, 0), |(c, t), i| (c + 1, t + (pitch[i] < row_pitch * 0.9) as usize));
    let set_closer = tight >= 2 && tight * 2 >= candidates;
    let close = |d: f32| size.is_none_or(|s| d <= s * 1.6) && (!set_closer || d < row_pitch * 0.9);
    // (A line that fills the first cell only continues it where it follows the row more
    // closely than rows follow each other, stays inside the first column, and no rule
    // runs between them over its text.)
    let wrapped = |i: usize| {
        let (above, below) = ((rows[i - 1].3.y0 + rows[i - 1].3.y1) * 0.5, (rows[i].3.y0 + rows[i].3.y1) * 0.5);
        let (x0, x1) = rows[i].2.iter().fold((f32::MAX, f32::MIN), |(a, b), s| (a.min(s.rect.x0), b.max(s.rect.x1)));
        let ruled_off = rulings.iter().any(|g| g.height() < 2.5 && g.width() >= 5.0 && g.x0 < x1 && g.x1 > x0 && (g.y0 + g.y1) * 0.5 > above && (g.y0 + g.y1) * 0.5 < below);
        size.is_none_or(|s| pitch[i] <= s * 1.6) && pitch[i] < row_pitch * 0.9 && cuts.first().is_none_or(|c| x1 < *c) && !ruled_off
    };
    let mut merged: Vec<(f32, f32, Vec<String>)> = Vec::new();
    // The rows that carry on the label of the row above (or of the row above that row's
    // other such lines), joined to it once the grid has been judged.
    let mut labels: Vec<usize> = Vec::new();
    for (i, r) in table.into_iter().enumerate() {
        if let Some(prev) = merged.last_mut()
            && close(pitch[i])
            && continues_row(&prev.2, &r.2, typical, r.0 - prev.1, (r.1 - r.0).max(1.0))
        {
            for (c, t) in prev.2.iter_mut().zip(&r.2) {
                if !t.is_empty() {
                    *c = join_text(c, t);
                }
            }
            prev.1 = r.1;
            stats.continuations += 1;
            continue;
        }
        let mut k = merged.len();
        while k > 0 && labels.contains(&(k - 1)) {
            k -= 1;
        }
        if k > 0 && continues_first_cell(&merged[k - 1].2, &r.2) && wrapped(i) {
            labels.push(merged.len());
        }
        merged.push(r);
    }
    let mut rows: Vec<Vec<String>> = merged.into_iter().map(|r| r.2).collect();

    // Structural checks.
    let typical = {
        let mut counts: Vec<usize> = rows.iter().map(filled).collect();
        counts.sort_unstable();
        counts.get(counts.len() / 2).copied().unwrap_or(0)
    };
    stats.rows = rows.len();
    stats.short_rows = rows.iter().enumerate().filter(|(_, r)| filled(r) + 1 < typical).map(|(i, _)| i + 1).collect();
    stats.empty_first = rows.iter().skip(1).filter(|r| r.first().is_some_and(String::is_empty)).count();
    stats.multi_cell_rows = rows.iter().filter(|r| filled(r) >= 2).count();
    if let Some(first_full) = rows.iter().position(|r| filled(r) >= typical.max(2)) {
        stats.split_rows = rows[first_full..]
            .windows(2)
            .filter(|w| {
                let disjoint = w[0].iter().zip(&w[1]).all(|(a, b)| a.is_empty() || b.is_empty());
                disjoint && filled(&w[0]) > 0 && filled(&w[1]) > 0
            })
            .count();
    }
    for c in 0..ncol {
        let vals: Vec<&str> = rows.iter().skip(1).filter_map(|r| r.get(c)).map(String::as_str).filter(|v| !v.is_empty()).collect();
        if vals.len() >= 4 {
            let num = vals.iter().filter(|v| looks_numeric(v)).count();
            if num * 10 >= vals.len() * 7 && num < vals.len() {
                stats.non_numeric.push((c, vals.len() - num));
            }
        }
    }
    // The wrapped labels join their rows (after the checks: a grid they would make look
    // sounder is judged as it is laid out).
    for &k in labels.iter().rev() {
        let line = rows.remove(k);
        rows[k - 1][0] = join_text(&rows[k - 1][0], &line[0]);
        stats.continuations += 1;
        stats.short_rows.retain(|&i| i != k + 1);
        stats.short_rows.iter_mut().filter(|i| **i > k + 1).for_each(|i| *i -= 1);
    }
    if rows.len() < 2 || ncol < 2 {
        issues.push(format!("{} 行 × {} 列しか検出できませんでした。範囲や列の区切りを確認してください", rows.len(), ncol));
    }
    if !stats.short_rows.is_empty() && rows.len() > 2 {
        let list: Vec<String> = stats.short_rows.iter().take(8).map(|i| i.to_string()).collect();
        issues.push(format!("セルの数が他の行より少ない行があります（{} 行目）。結合セルや読み取り漏れの可能性があります", list.join(", ")));
    }
    if stats.spanning > 0 {
        issues.push(format!("{} か所の文字列が複数の列にまたがっています。列の区切りが合っていない可能性があります", stats.spanning));
    }
    for &(c, n) in &stats.non_numeric {
        issues.push(format!("{} 列目は数値の列ですが、数値でないセルが {n} 個あります", c + 1));
    }
    if stats.continuations > 0 && issues.is_empty() && source == TableSource::Ocr {
        issues.push(format!("複数行のセルを {} か所で結合しました。OCR 由来なので結合結果を確認してください", stats.continuations));
    }
    (TableResult { rows, issues, source }, stats)
}

/// Split structured-text lines inside the region into segments at wide gaps.
fn segments_from_rich(p: &RichPage, region: RectF) -> Vec<Seg> {
    let mut out = Vec::new();
    for b in &p.blocks {
        let RichBlock::Text { lines, .. } = b else { continue };
        for l in lines {
            line_segments(l, region, true, &mut out);
        }
    }
    out
}

/// The segments of one line inside the region (see [`segments_from_rich`]); with
/// `sup_marks`, a "^" before each run of superscript.
fn line_segments(l: &RichLine, region: RectF, sup_marks: bool, out: &mut Vec<Seg>) {
    let mut sizes: Vec<f32> = l.chars.iter().map(|c| c.size).collect();
    sizes.sort_by(f32::total_cmp);
    let med = sizes.get(sizes.len() / 2).copied().unwrap_or(8.0);
    let line_cy = (l.bbox.y0 + l.bbox.y1) * 0.5;
    let mut cur: Option<(RectF, String, f32)> = None;
    let mut space = false;
    let mut in_sup = false;
    for c in &l.chars {
        let (cx, cy) = c.bbox.center();
        if !region.contains(cx, cy) {
            continue;
        }
        // Spaces fill the gaps between columns: they only mark a word break.
        if c.c.is_whitespace() {
            space = true;
            continue;
        }
        let sup = c.size < med * 0.8 && cy < line_cy - med * 0.1;
        let mut piece = String::new();
        if sup && !in_sup && sup_marks {
            piece.push('^');
        }
        in_sup = sup;
        piece.push(c.c);
        match &mut cur {
            Some((r, t, last_x1)) if c.bbox.x0 - *last_x1 < med.max(4.0) * 0.6 => {
                *r = r.union(&c.bbox);
                if space {
                    t.push(' ');
                }
                t.push_str(&piece);
                *last_x1 = c.bbox.x1;
            }
            _ => {
                if let Some((r, t, _)) = cur.take() {
                    out.push(Seg { rect: r, text: t });
                }
                cur = Some((c.bbox, piece, c.bbox.x1));
            }
        }
        space = false;
    }
    if let Some((r, t, _)) = cur {
        out.push(Seg { rect: r, text: t });
    }
}

fn rulings(p: &RichPage, region: RectF) -> Vec<RectF> {
    p.blocks
        .iter()
        .filter_map(|b| match b {
            RichBlock::Vector { bbox } if bbox.width() < 2.5 || bbox.height() < 2.5 => Some(*bbox),
            _ => None,
        })
        .filter(|r| r.x1 > region.x0 && r.x0 < region.x1 && r.y1 > region.y0 && r.y0 < region.y1)
        .collect()
}

/// The region of a table's text grown to the rules drawn around and across it (the
/// table's box): rules that come within `margin` of the region and are not much
/// longer than the region itself (a rule between page columns is not the table's).
pub(crate) fn ruled_extent(p: &RichPage, region: RectF, margin: f32) -> RectF {
    let near = RectF { x0: region.x0 - margin, y0: region.y0 - margin, x1: region.x1 + margin, y1: region.y1 + margin };
    rulings(p, near)
        .into_iter()
        .filter(|r| r.width() <= region.width() * 2.0 + margin && r.height() <= region.height() * 2.0 + margin)
        .fold(region, |acc, r| acc.union(&r))
}

/// The rows of a table in the reflow (tab-separated cells, empty cells kept), from the
/// segments of the table's own `lines` (text around the table that its region happens
/// to cover stays out); None when no grid of two columns and two rows comes out.
pub(crate) fn grid_rows(p: &RichPage, lines: &[&RichLine], region: RectF) -> Option<Vec<String>> {
    // Text set mostly in a monospaced font is a listing (code, a data file), not a
    // table, even where it falls into columns. (By the name too: some PDFs do not
    // flag their Courier as monospaced.)
    let monospaced = |f: &crate::text::FontInfo| {
        let n = f.name.to_ascii_lowercase();
        f.monospaced || ["courier", "consolas", "menlo", "typewriter", "cmtt", "sftt"].iter().any(|k| n.contains(k)) || (n.contains("mono") && !n.contains("monotype"))
    };
    let (mono, all) = lines.iter().flat_map(|l| l.chars.iter()).filter(|c| !c.c.is_whitespace()).fold((0usize, 0usize), |(m, a), c| {
        (m + p.fonts.get(c.font as usize).is_some_and(monospaced) as usize, a + 1)
    });
    if mono * 2 > all {
        return None;
    }
    let mut segs = Vec::new();
    for l in lines {
        line_segments(l, region, false, &mut segs);
    }
    let mut sizes: Vec<f32> = lines.iter().flat_map(|l| l.chars.iter()).filter(|c| !c.c.is_whitespace()).map(|c| c.size).collect();
    sizes.sort_by(f32::total_cmp);
    let r = rulings(p, region);
    let (t, stats) = build_grid_sized(segs, region, &r, TableSource::TextLayer, sizes.get(sizes.len() / 2).copied());
    if t.rows.len() < 2 || t.cols() < 2 || stats.doubtful() {
        return None;
    }
    Some(t.rows.iter().map(|row| row.iter().map(|c| c.trim().replace('\u{25E6}', "\u{B0}")).collect::<Vec<_>>().join("\t")).collect())
}

fn extract(eng: &Engine, page: u32, region: RectF, ocr: Option<&dyn crate::ocr::OcrEngine>, store: &crate::ocr::OcrStore) -> Result<TableResult, String> {
    let pg = eng.load_page(page as i32).map_err(|e| e.to_string())?;
    let b = pg.bounds().map_err(|e| e.to_string())?;
    let tp = pg.to_text_page(reflow_flags() | mupdf::TextPageFlags::COLLECT_VECTORS).map_err(|e| e.to_string())?;
    let rich = RichPage::from_page(&pg, &tp, b.width(), b.height());
    let lines = rulings(&rich, region);
    let forced = store.get(page).is_some_and(|o| o.forced);
    let segs = segments_from_rich(&rich, region);
    let usable = segs.iter().map(|s| s.text.chars().count()).sum::<usize>() >= 3 && crate::reflow::needs_ocr(&rich).is_none();
    if usable && !forced {
        return Ok(build_table(segs, region, &lines, TableSource::TextLayer));
    }
    // OCR the region at 300 dpi (table text is small).
    let Some(ocr) = ocr else { return Err("OCR_REQUIRED".into()) };
    let dl = pg.to_display_list(false).map_err(|e| e.to_string())?;
    let scale = 300.0 / 72.0;
    let pad = 4.0;
    let crop = RectF { x0: region.x0 - pad, y0: region.y0 - pad, x1: region.x1 + pad, y1: region.y1 + pad };
    let (_, _, png) = crate::render::render_region_png(&dl, crop, scale)?;
    let img = image::load_from_memory(&png).map_err(|e| e.to_string())?.to_rgb8();
    let res = ocr.recognize(&img).map_err(|e| e.to_string())?;
    let segs = res
        .lines
        .into_iter()
        .map(|l| Seg {
            rect: RectF { x0: crop.x0 + l.bbox[0] / scale, y0: crop.y0 + l.bbox[1] / scale, x1: crop.x0 + l.bbox[2] / scale, y1: crop.y0 + l.bbox[3] / scale },
            text: l.text,
        })
        .collect();
    Ok(build_table(segs, region, &lines, TableSource::Ocr))
}

impl Document {
    /// Extract a table from a page region on a background thread. Returns
    /// `Err("OCR_REQUIRED")` when the region has no usable text and no OCR
    /// engine was given.
    pub fn extract_table(&self, page: u32, region: RectF, ocr: Option<Arc<dyn crate::ocr::OcrEngine>>) -> Receiver<Result<TableResult, String>> {
        let (tx, rx) = bounded(1);
        let path = self.info().path.clone();
        let password = self.password();
        let waker = self.waker();
        let store = self.ocr_store().clone();
        std::thread::Builder::new()
            .name("strata-table".into())
            .spawn(move || {
                let r = open_engine(&path, password.as_deref()).map_err(|e| e.to_string()).and_then(|(eng, _)| extract(&eng, page, region, ocr.as_deref(), &store));
                let _ = tx.send(r);
                waker();
            })
            .ok();
        rx
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(x0: f32, y0: f32, x1: f32, text: &str) -> Seg {
        Seg { rect: RectF { x0, y0, x1, y1: y0 + 10.0 }, text: text.into() }
    }

    fn region() -> RectF {
        RectF { x0: 0.0, y0: 0.0, x1: 300.0, y1: 200.0 }
    }

    #[test]
    fn simple_grid_without_rulings() {
        let segs = vec![
            seg(10.0, 10.0, 60.0, "Name"),
            seg(110.0, 10.0, 150.0, "Age"),
            seg(210.0, 10.0, 260.0, "City"),
            seg(10.0, 30.0, 50.0, "Alice"),
            seg(110.0, 30.0, 125.0, "30"),
            seg(210.0, 30.0, 250.0, "Tokyo"),
            seg(10.0, 50.0, 45.0, "Bob"),
            seg(110.0, 50.0, 125.0, "41"),
            seg(210.0, 50.0, 255.0, "Osaka"),
        ];
        let t = build_table(segs, region(), &[], TableSource::TextLayer);
        assert_eq!(t.rows, vec![vec!["Name", "Age", "City"], vec!["Alice", "30", "Tokyo"], vec!["Bob", "41", "Osaka"]]);
        assert!(t.issues.is_empty(), "{:?}", t.issues);
        assert_eq!(t.to_csv(), "Name,Age,City\r\nAlice,30,Tokyo\r\nBob,41,Osaka\r\n");
    }

    #[test]
    fn spanning_header_and_continuation_line() {
        let segs = vec![
            seg(10.0, 10.0, 250.0, "Measurements of the samples"),
            seg(10.0, 30.0, 60.0, "Sample"),
            seg(110.0, 30.0, 160.0, "Porosity"),
            seg(210.0, 30.0, 260.0, "Note"),
            seg(10.0, 50.0, 40.0, "S1"),
            seg(110.0, 50.0, 125.0, "12.5"),
            seg(210.0, 50.0, 280.0, "flow bands"),
            seg(210.0, 62.0, 270.0, "near top"),
            seg(10.0, 80.0, 40.0, "S2"),
            seg(110.0, 80.0, 125.0, "8.1"),
            seg(210.0, 80.0, 250.0, "fracture"),
        ];
        let t = build_table(segs, region(), &[], TableSource::TextLayer);
        assert_eq!(t.cols(), 3);
        assert_eq!(t.rows[2], vec!["S1", "12.5", "flow bands near top"]);
        assert!(!t.issues.is_empty(), "the spanning title row should be reported");
    }

    fn seg_h(x0: f32, y0: f32, x1: f32, h: f32, text: &str) -> Seg {
        Seg { rect: RectF { x0, y0, x1, y1: y0 + h }, text: text.into() }
    }

    #[test]
    fn tight_rows_stay_apart() {
        // Lines 10 apart with boxes 13 high; a subscript in "H2O" makes its box
        // reach lower still.
        let segs = vec![
            seg_h(10.0, 10.0, 60.0, 13.0, "Gas"),
            seg_h(110.0, 10.0, 150.0, 13.0, "Mass"),
            seg_h(10.0, 20.0, 50.0, 16.0, "H2O"),
            seg_h(110.0, 20.0, 125.0, 13.0, "18"),
            seg_h(10.0, 30.0, 50.0, 13.0, "CO2"),
            seg_h(110.0, 30.0, 125.0, 13.0, "44"),
            seg_h(10.0, 40.0, 50.0, 13.0, "N2"),
            seg_h(110.0, 40.0, 125.0, 13.0, "28"),
        ];
        let t = build_table(segs, region(), &[], TableSource::TextLayer);
        assert_eq!(t.rows, vec![vec!["Gas", "Mass"], vec!["H2O", "18"], vec!["CO2", "44"], vec!["N2", "28"]]);
    }

    #[test]
    fn rows_with_empty_first_cell_that_do_not_continue() {
        let segs = vec![
            seg(10.0, 10.0, 60.0, "Site"),
            seg(110.0, 10.0, 150.0, "Depth"),
            seg(210.0, 10.0, 260.0, "Note"),
            seg(10.0, 30.0, 50.0, "A"),
            seg(110.0, 30.0, 125.0, "12.5"),
            seg(210.0, 30.0, 260.0, "cored"),
            // A second depth for site A: a number under a number.
            seg(110.0, 42.0, 125.0, "14.0"),
            // A note where the row above has none.
            seg(10.0, 60.0, 50.0, "B"),
            seg(110.0, 60.0, 125.0, "8.1"),
            seg(210.0, 72.0, 260.0, "lost"),
            // The rest of a wrapped note.
            seg(10.0, 90.0, 50.0, "C"),
            seg(110.0, 90.0, 125.0, "3.3"),
            seg(210.0, 90.0, 280.0, "flow bands"),
            seg(210.0, 102.0, 270.0, "near top"),
        ];
        let (t, stats) = build_grid(segs, region(), &[], TableSource::TextLayer);
        assert_eq!(
            t.rows,
            vec![
                vec!["Site", "Depth", "Note"],
                vec!["A", "12.5", "cored"],
                vec!["", "14.0", ""],
                vec!["B", "8.1", ""],
                vec!["", "", "lost"],
                vec!["C", "3.3", "flow bands near top"],
            ]
        );
        assert_eq!(stats.continuations, 1);
        assert_eq!(stats.empty_first, 2);
        assert_eq!(stats.short_rows, vec![3, 5]);
    }

    #[test]
    fn a_row_of_dashes_is_no_continuation() {
        let segs = vec![
            seg(10.0, 10.0, 60.0, "Unit"),
            seg(110.0, 10.0, 150.0, "Site"),
            seg(160.0, 10.0, 190.0, "A"),
            seg(210.0, 10.0, 260.0, "Note"),
            seg(10.0, 30.0, 50.0, "U1"),
            seg(110.0, 30.0, 150.0, "V3"),
            seg(160.0, 30.0, 170.0, "1"),
            seg(210.0, 30.0, 280.0, "breccia"),
            // Close below, first two cells empty: a row of its own all the same.
            seg(160.0, 42.0, 170.0, "–"),
            seg(210.0, 42.0, 280.0, "fine deposit"),
        ];
        let t = build_table(segs, region(), &[], TableSource::TextLayer);
        assert_eq!(t.rows.len(), 3, "{:?}", t.rows);
        assert_eq!(t.rows[2], vec!["", "", "–", "fine deposit"]);
    }

    #[test]
    fn raised_mark_at_the_start_of_a_row() {
        // "SiO2" with a footnote mark set as a line of its own, raised: the mark comes
        // first in the order of heights, the row is still that of the label.
        let segs = vec![
            seg_h(10.0, 10.0, 60.0, 12.0, "Oxide"),
            seg_h(110.0, 10.0, 150.0, 12.0, "S1"),
            seg_h(10.0, 30.0, 40.0, 13.5, "SiO2"),
            seg_h(41.0, 27.5, 45.0, 8.0, "a"),
            seg_h(110.0, 30.0, 140.0, 12.0, "44.65"),
            seg_h(10.0, 50.0, 40.0, 13.5, "TiO2"),
            seg_h(110.0, 50.0, 140.0, 12.0, "4.64"),
        ];
        let t = build_table(segs, region(), &[], TableSource::TextLayer);
        assert_eq!(t.rows, vec![vec!["Oxide", "S1"], vec!["SiO2 a", "44.65"], vec!["TiO2", "4.64"]]);
    }

    #[test]
    fn doubtful_grids() {
        let clean = vec![
            seg(10.0, 10.0, 60.0, "Name"),
            seg(110.0, 10.0, 150.0, "Age"),
            seg(10.0, 30.0, 50.0, "Alice"),
            seg(110.0, 30.0, 125.0, "30"),
            seg(10.0, 50.0, 45.0, "Bob"),
            seg(110.0, 50.0, 125.0, "41"),
        ];
        assert!(!build_grid(clean, region(), &[], TableSource::TextLayer).1.doubtful());
        // A box of text: one cell in most rows.
        let boxed = vec![
            seg(10.0, 10.0, 60.0, "Article"),
            seg(110.0, 10.0, 150.0, "Info"),
            seg(10.0, 30.0, 90.0, "Received 1 May"),
            seg(10.0, 50.0, 90.0, "Accepted 2 June"),
            seg(10.0, 70.0, 90.0, "Keywords:"),
        ];
        assert!(build_grid(boxed, region(), &[], TableSource::TextLayer).1.doubtful());
        // Two columns of numbers taken for one: numbers side by side in a cell.
        let mut merged = vec![seg(10.0, 10.0, 40.0, "Run"), seg(110.0, 10.0, 160.0, "a b")];
        for (k, y) in [30.0, 50.0, 70.0].into_iter().enumerate() {
            merged.push(seg(10.0, y, 40.0, &format!("R{k}")));
            merged.push(seg(110.0, y, 125.0, "7.9"));
            merged.push(seg(126.0, y, 141.0, "8.0"));
        }
        let (_, stats) = build_grid(merged, region(), &[], TableSource::TextLayer);
        assert!(stats.crowded_numbers >= 2 && stats.doubtful(), "{stats:?}");
        // Rows split in two: the values of each sample half a line above its label.
        let mut split = vec![seg(10.0, 10.0, 60.0, "Sample"), seg(110.0, 10.0, 150.0, "Porosity"), seg(210.0, 10.0, 260.0, "H2O")];
        for k in 0..4 {
            let y = 30.0 + 30.0 * k as f32;
            split.push(seg(210.0, y, 240.0, "0.10"));
            split.push(seg(10.0, y + 12.0, 50.0, &format!("S{k}")));
            split.push(seg(110.0, y + 12.0, 130.0, "72"));
        }
        let (_, stats) = build_grid(split, region(), &[], TableSource::TextLayer);
        assert!(stats.split_rows >= 2 && stats.doubtful(), "{stats:?}");
    }

    #[test]
    fn crowded_cells_are_counted() {
        // Three columns, but the middle one is set so close to the first in the
        // second row that no gutter separates them: two segments land in one cell.
        let segs = vec![
            seg(10.0, 10.0, 60.0, "Name"),
            seg(210.0, 10.0, 260.0, "City"),
            seg(10.0, 30.0, 50.0, "Alice"),
            seg(55.0, 30.0, 70.0, "30"),
            seg(210.0, 30.0, 250.0, "Tokyo"),
        ];
        let (_, stats) = build_grid(segs, region(), &[], TableSource::TextLayer);
        assert_eq!(stats.crowded, 1);
        assert_eq!(stats.segs, 5);
    }

    #[test]
    fn evenly_set_lines_are_rows_of_their_own() {
        // Lines of 8-point text 15 apart (the heading a little further), first cells
        // left empty under a label that spans them: every line is a row (the lines of
        // a cell would sit closer).
        let lines = |pitch: f32| {
            let h = pitch - 2.0;
            let mut segs = vec![seg_h(10.0, 10.0, 60.0, h, "Period"), seg_h(110.0, 10.0, 150.0, h, "Epoch"), seg_h(210.0, 10.0, 260.0, h, "Rock")];
            for (k, (period, epoch, rock)) in [("Q", "Holocene", "Gravel"), ("", "Pleistocene", "Sand"), ("N", "Pliocene", "Silt"), ("", "Miocene", "Tuff")].into_iter().enumerate() {
                let y = 13.0 + pitch * (k + 1) as f32;
                if !period.is_empty() {
                    segs.push(seg_h(10.0, y, 30.0, h, period));
                }
                segs.push(seg_h(110.0, y, 160.0, h, epoch));
                segs.push(seg_h(210.0, y, 250.0, h, rock));
            }
            segs
        };
        let (t, stats) = build_grid_sized(lines(15.0), region(), &[], TableSource::TextLayer, Some(8.0));
        assert_eq!(stats.continuations, 0);
        assert_eq!(t.rows.len(), 5);
        assert_eq!(t.rows[2], vec!["", "Pleistocene", "Sand"]);
        // 10 apart, as lines of text are set: lines with empty first cells continue the
        // row above.
        let (t, stats) = build_grid_sized(lines(10.0), region(), &[], TableSource::TextLayer, Some(8.0));
        assert_eq!(stats.continuations, 2);
        assert_eq!(t.rows[1], vec!["Q", "Holocene Pleistocene", "Gravel Sand"]);
    }

    #[test]
    fn second_lines_of_cells_no_closer_than_the_rows() {
        // 7-point text: the second lines of cells 8 below the first, the next row 7
        // below them (the first row 8 below the heading). The rows are not set apart:
        // the second lines join their rows.
        let mut segs = vec![seg_h(10.0, 10.0, 60.0, 7.0, "Term"), seg_h(110.0, 10.0, 160.0, 7.0, "Definition")];
        let mut y = 18.0;
        for term in ["Drive", "Core", "Gap"] {
            segs.push(seg_h(10.0, y, 40.0, 7.0, term));
            segs.push(seg_h(110.0, y, 260.0, 7.0, "The part of a core that is"));
            segs.push(seg_h(110.0, y + 8.0, 200.0, 7.0, "taken in one run."));
            y += 15.0;
        }
        let (t, stats) = build_grid_sized(segs, region(), &[], TableSource::TextLayer, Some(7.0));
        assert_eq!(stats.continuations, 3);
        assert_eq!(t.rows[2], vec!["Core", "The part of a core that is taken in one run."]);
    }

    #[test]
    fn a_column_whose_gutter_is_covered() {
        // Long references run into the last column, so no gutter shows: its heading
        // and some of its values crowd the cells of the column before it.
        let big = RectF { x0: 0.0, y0: 0.0, x1: 300.0, y1: 450.0 };
        let mut segs = vec![seg(10.0, 10.0, 60.0, "Feature"), seg(100.0, 10.0, 140.0, "Reference"), seg(150.0, 10.0, 190.0, "Model")];
        for k in 0..20 {
            let y = 30.0 + 20.0 * k as f32;
            segs.push(seg(10.0, y, 40.0, &format!("F{k}")));
            if k % 7 == 0 {
                segs.push(seg(100.0, y, 140.0, "Author 2007"));
                segs.push(seg(150.0, y, 190.0, "Other 2018"));
            } else {
                segs.push(seg(100.0, y, 200.0, "Author and Coauthor 1993"));
            }
        }
        let (_, stats) = build_grid(segs, big, &[], TableSource::TextLayer);
        assert_eq!(stats.missed_column, 3, "{stats:?}");
        assert!(stats.crowded * 4 <= stats.rows && stats.doubtful(), "{stats:?}");
    }

    #[test]
    fn the_rules_around_a_table() {
        let rule = |x0: f32, y0: f32, x1: f32, y1: f32| RichBlock::Vector { bbox: RectF { x0, y0, x1, y1 } };
        let page = RichPage {
            blocks: vec![
                // The table's box: rules wider than its text, the bottom one a little
                // below the last row, a rule down the middle.
                rule(50.0, 98.0, 250.0, 98.5),
                rule(50.0, 155.0, 250.0, 155.5),
                rule(150.0, 98.0, 150.5, 155.5),
                // A rule between the page's columns, and one far below.
                rule(205.0, 0.0, 205.5, 800.0),
                rule(50.0, 300.0, 250.0, 300.5),
            ],
            ..Default::default()
        };
        let text = RectF { x0: 100.0, y0: 100.0, x1: 200.0, y1: 150.0 };
        assert_eq!(ruled_extent(&page, text, 10.0), RectF { x0: 50.0, y0: 98.0, x1: 250.0, y1: 155.5 });
    }

    #[test]
    fn a_line_from_the_next_column() {
        let mut segs = vec![seg(10.0, 10.0, 50.0, "Site"), seg(110.0, 10.0, 150.0, "Depth")];
        for (k, y) in [30.0, 50.0].into_iter().enumerate() {
            segs.push(seg(10.0, y, 40.0, &format!("S{k}")));
            segs.push(seg(110.0, y, 130.0, "12"));
        }
        let (_, stats) = build_grid(segs.clone(), region(), &[], TableSource::TextLayer);
        assert_eq!(stats.stray_lines, 0);
        assert!(!stats.doubtful());
        // The end of a sentence of the running text beside the table, level with
        // its first row.
        segs.push(seg(190.0, 0.0, 280.0, "as shown before):"));
        let (_, stats) = build_grid(segs, region(), &[], TableSource::TextLayer);
        assert_eq!(stats.stray_lines, 1);
        assert!(stats.doubtful());
    }

    #[test]
    fn a_heading_wider_than_its_column_after_a_filled_cell() {
        // "Sample Type" is centred over a narrow column and reaches into the gutter
        // before it: it is the second column's heading, not more of the first's.
        let mut segs = vec![seg(10.0, 10.0, 60.0, "Gear"), seg(88.0, 10.0, 140.0, "Sample Type"), seg(160.0, 10.0, 190.0, "Depth")];
        for (k, y) in [30.0, 50.0, 70.0].into_iter().enumerate() {
            segs.push(seg(10.0, y, 80.0, &format!("Dredge {k}")));
            segs.push(seg(110.0, y, 130.0, "Rock"));
            segs.push(seg(160.0, y, 180.0, "1310"));
        }
        let (t, stats) = build_grid(segs.clone(), region(), &[], TableSource::TextLayer);
        assert_eq!(t.rows[0], vec!["Gear", "Sample Type", "Depth"]);
        assert_eq!((stats.spanning, stats.crowded), (1, 0));
        // Not when the next column has a segment of its own in the line: the wide
        // one stays where it starts.
        // A note under the table stays with its mark.
        let mut noted = segs.clone();
        noted.push(seg(10.0, 90.0, 14.0, "a"));
        noted.push(seg(16.0, 90.0, 200.0, "Mean of three runs per site"));
        let (t, _) = build_grid(noted, region(), &[], TableSource::TextLayer);
        assert_eq!(t.rows[4], vec!["a Mean of three runs per site", "", ""]);
        segs[1] = seg(88.0, 10.0, 118.0, "Sample");
        segs.insert(2, seg(120.0, 10.0, 140.0, "Type"));
        let (t, _) = build_grid(segs, region(), &[], TableSource::TextLayer);
        assert_eq!(t.rows[0], vec!["Gear Sample", "Type", "Depth"]);
    }

    fn vrule(x: f32) -> RectF {
        RectF { x0: x - 0.25, y0: 5.0, x1: x + 0.25, y1: 195.0 }
    }

    #[test]
    fn a_ruling_after_the_first_column_only() {
        // The labels ruled off from the values, the values' columns apart by gutters
        // alone: all four columns (not the labels and one column of crowded values).
        let mut segs = vec![seg(10.0, 10.0, 60.0, "Sample"), seg(110.0, 10.0, 140.0, "SiO2"), seg(170.0, 10.0, 200.0, "TiO2"), seg(230.0, 10.0, 260.0, "MgO")];
        for (k, y) in [30.0, 50.0, 70.0].into_iter().enumerate() {
            // (The labels' boxes reach over the ruling's line.)
            segs.push(seg(10.0, y, 90.5, &format!("Sample S{k}")));
            segs.push(seg(110.0, y, 135.0, "50.1"));
            segs.push(seg(170.0, y, 190.0, "1.2"));
            segs.push(seg(230.0, y, 250.0, "6.3"));
        }
        let (t, stats) = build_grid(segs, region(), &[vrule(90.0)], TableSource::TextLayer);
        assert_eq!(t.rows[0], vec!["Sample", "SiO2", "TiO2", "MgO"]);
        assert_eq!(t.rows[1], vec!["Sample S0", "50.1", "1.2", "6.3"]);
        assert!(!stats.doubtful(), "{stats:?}");
    }

    #[test]
    fn rulings_between_groups_of_columns() {
        // Rulings after the labels, between two groups of two columns and before the
        // notes: half of the ruled cells hold two columns.
        let mut segs = vec![seg(10.0, 10.0, 35.0, "Site"), seg(55.0, 10.0, 75.0, "Fe"), seg(90.0, 10.0, 110.0, "Mg"), seg(135.0, 10.0, 155.0, "Fe"), seg(170.0, 10.0, 190.0, "Mg"), seg(215.0, 10.0, 240.0, "Note")];
        for (k, y) in [30.0, 50.0, 70.0].into_iter().enumerate() {
            segs.push(seg(10.0, y, 35.0, &format!("S{k}")));
            for x in [55.0, 90.0, 135.0, 170.0] {
                segs.push(seg(x, y, x + 20.0, "0.12"));
            }
            segs.push(seg(215.0, y, 260.0, "cored"));
        }
        let t = build_table(segs, region(), &[vrule(45.0), vrule(125.0), vrule(205.0)], TableSource::TextLayer);
        assert_eq!(t.rows[0], vec!["Site", "Fe", "Mg", "Fe", "Mg", "Note"]);
        assert_eq!(t.rows[3], vec!["S2", "0.12", "0.12", "0.12", "0.12", "cored"]);
    }

    #[test]
    fn a_fully_ruled_table_keeps_its_cells() {
        // Every column ruled; a value and its unit set apart in each cell of the middle
        // column: one cell, not two columns.
        let mut segs = vec![seg(10.0, 10.0, 60.0, "Name"), seg(100.0, 10.0, 130.0, "Depth"), seg(210.0, 10.0, 250.0, "Note")];
        for (k, y) in [30.0, 50.0, 70.0].into_iter().enumerate() {
            segs.push(seg(10.0, y, 50.0, &format!("Core {k}")));
            segs.push(seg(100.0, y, 120.0, "12.5"));
            segs.push(seg(165.0, y, 180.0, "km"));
            segs.push(seg(210.0, y, 250.0, "cored"));
        }
        let t = build_table(segs, region(), &[vrule(80.0), vrule(190.0)], TableSource::TextLayer);
        assert_eq!(t.rows[0], vec!["Name", "Depth", "Note"]);
        assert_eq!(t.rows[1], vec!["Core 0", "12.5 km", "cored"]);
    }

    #[test]
    fn a_label_wrapped_onto_two_lines() {
        // 8-point text, rows 20 apart; the first row's label runs onto a line `wrap`
        // below it that fills no other cell.
        let table = |label: &str, (second, x1): (&str, f32), wrap: f32| {
            let mut segs = vec![seg_h(10.0, 10.0, 60.0, 8.0, "Site"), seg_h(110.0, 10.0, 150.0, 8.0, "Depth"), seg_h(210.0, 10.0, 260.0, 8.0, "Gear")];
            segs.push(seg_h(10.0, 30.0, 70.0, 8.0, label));
            segs.push(seg_h(110.0, 30.0, 130.0, 8.0, "1310"));
            segs.push(seg_h(210.0, 30.0, 250.0, 8.0, "dredge"));
            segs.push(seg_h(10.0, 30.0 + wrap, x1, 8.0, second));
            for (k, site) in ["Saddle", "Flank"].into_iter().enumerate() {
                let y = 50.0 + wrap + 20.0 * k as f32;
                segs.push(seg_h(10.0, y, 50.0, 8.0, site));
                segs.push(seg_h(110.0, y, 130.0, 8.0, "1650"));
                segs.push(seg_h(210.0, y, 250.0, 8.0, "dredge"));
            }
            segs
        };
        let grid = |segs: Vec<Seg>, rulings: &[RectF]| build_grid_sized(segs, region(), rulings, TableSource::TextLayer, Some(8.0));
        // Closer than the rows: one cell.
        let (t, stats) = grid(table("Ridge crest", ("(summit)", 60.0), 10.0), &[]);
        assert_eq!(t.rows[1], vec!["Ridge crest (summit)", "1310", "dredge"]);
        assert_eq!((t.rows.len(), stats.continuations, stats.rows), (4, 1, 5));
        assert!(stats.short_rows.is_empty() && !stats.doubtful(), "{stats:?}");
        // On three lines.
        let mut segs = table("Ridge crest", ("(summit", 60.0), 10.0);
        segs.push(seg_h(10.0, 50.0, 40.0, 8.0, "area)"));
        let (t, stats) = grid(segs, &[]);
        assert_eq!(t.rows[1], vec!["Ridge crest (summit area)", "1310", "dredge"]);
        assert_eq!((t.rows.len(), stats.continuations), (4, 2));
        // A rule between the lines, the lines as far apart as the rows, a number under a
        // number, a line reaching past the first column: a row of its own.
        let rule = RectF { x0: 5.0, y0: 39.0, x1: 280.0, y1: 39.5 };
        for (segs, rulings) in [
            (table("Ridge crest", ("(summit)", 60.0), 10.0), vec![rule]),
            (table("Ridge crest", ("(summit)", 60.0), 20.0), vec![]),
            (table("12", ("13", 25.0), 10.0), vec![]),
            (table("Ridge crest", ("dredged twice, see text", 100.0), 10.0), vec![]),
        ] {
            let (t, stats) = grid(segs, &rulings);
            assert_eq!((t.rows.len(), stats.continuations), (5, 0), "{:?}", t.rows);
        }
    }

    #[test]
    fn rulings_define_columns_and_csv_quotes() {
        let segs = vec![seg(5.0, 10.0, 95.0, "a, b"), seg(105.0, 10.0, 150.0, "c"), seg(5.0, 30.0, 40.0, "d\"e"), seg(105.0, 30.0, 140.0, "f")];
        let lines = vec![RectF { x0: 99.5, y0: 0.0, x1: 100.5, y1: 190.0 }];
        let t = build_table(segs, region(), &lines, TableSource::TextLayer);
        assert_eq!(t.to_csv(), "\"a, b\",c\r\n\"d\"\"e\",f\r\n");
    }
}
