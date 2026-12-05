//! Character clean-up of one line before it becomes text: invisible and
//! exotic spaces, spaces MuPDF invents or misses, doubled glyphs from broken
//! ToUnicode maps, and Symbol-font private-use code points.

use crate::glyphs::symbol_char;
use crate::rich::RichChar;
use crate::text::FontInfo;

fn is_zero_width(c: char) -> bool {
    matches!(c, '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{2060}' | '\u{FEFF}')
}

fn is_exotic_space(c: char) -> bool {
    matches!(c, '\u{00A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}')
}

/// A line set letter-spaced ("a r t i c l e  i n f o", "S U M M A R Y"), whose
/// letters come with a space between each: the spaces stay only where the gap
/// between the letters is clearly wider than between the others (the word
/// spaces).
fn unspace_letters(chars: &[RichChar]) -> Option<Vec<RichChar>> {
    let letters: Vec<&RichChar> = chars.iter().filter(|c| !c.c.is_whitespace()).collect();
    // Runs of non-space characters between spaces: nearly all single letters.
    let mut runs: Vec<usize> = Vec::new();
    let mut n = 0;
    for c in chars {
        if c.c.is_whitespace() {
            if n > 0 {
                runs.push(n);
            }
            n = 0;
        } else {
            n += 1;
        }
    }
    if n > 0 {
        runs.push(n);
    }
    let singles = runs.iter().filter(|&&r| r == 1).count();
    if letters.len() < 4 || runs.len() < 4 || singles * 10 < runs.len() * 8 || !letters.iter().all(|c| c.c.is_alphabetic() || c.c == '-') {
        return None;
    }
    let gaps: Vec<f32> = letters.windows(2).map(|w| w[1].bbox.x0 - w[0].bbox.x1).collect();
    let mut sorted = gaps.clone();
    sorted.sort_by(f32::total_cmp);
    let median = sorted[sorted.len() / 2];
    let em = letters.iter().map(|c| c.size).fold(0.0f32, f32::max);
    let word = |g: f32| g > median * 1.6 && g > median + em * 0.12;
    let mut out: Vec<RichChar> = Vec::with_capacity(letters.len() + 4);
    for (k, c) in letters.iter().enumerate() {
        if k > 0 && word(gaps[k - 1]) {
            let mut sp = **c;
            sp.c = ' ';
            out.push(sp);
        }
        out.push(**c);
    }
    Some(out)
}

/// A soft hyphen (U+00AD) inside a line, between letters or digits, that takes room:
/// the next glyph starts where it ends. That is a hyphen or a range dash the font
/// encodes as U+00AD ("10­20 ka", "II­IV", "U­Pb"). The soft hyphens publishers leave
/// in the text before words ("in ­Word", "× ­10³") take no room and stay
/// soft hyphens, to be dropped.
fn drawn_soft_hyphen(before: Option<&RichChar>, shy: &RichChar, after: Option<&RichChar>) -> bool {
    let (Some(a), Some(b)) = (before, after) else { return false };
    let w = shy.bbox.width();
    a.c.is_alphanumeric() && b.c.is_alphanumeric() && w > shy.size * 0.1 && (b.bbox.x0 - shy.bbox.x1).abs() < w * 0.3
}

/// The characters of a horizontal line without its ruby (furigana): kana in small type
/// above the base text. `None` when the line has none.
pub(super) fn without_ruby(chars: &[RichChar]) -> Option<Vec<RichChar>> {
    let mut sizes: Vec<f32> = chars.iter().filter(|c| !c.c.is_whitespace()).map(|c| c.size).collect();
    sizes.sort_by(f32::total_cmp);
    let med = sizes.get(sizes.len() / 2).copied().unwrap_or(0.0);
    let base_mid = {
        let mut mids: Vec<f32> = chars.iter().filter(|c| c.size >= med * 0.9 && !c.c.is_whitespace()).map(|c| (c.bbox.y0 + c.bbox.y1) / 2.0).collect();
        mids.sort_by(f32::total_cmp);
        mids.get(mids.len() / 2).copied().unwrap_or(0.0)
    };
    let ruby = |c: &RichChar| matches!(c.c as u32, 0x3040..=0x30FF) && c.size < med * 0.7 && (c.bbox.y0 + c.bbox.y1) / 2.0 < base_mid - med * 0.3;
    chars.iter().any(ruby).then(|| chars.iter().filter(|c| !ruby(c)).copied().collect())
}

/// Clean the characters of one line (horizontal text).
/// Signs that take a word space on both sides in prose.
const RELATIONS: [char; 9] = ['≤', '≥', '<', '>', '=', '±', '×', '→', '≈'];

pub(super) fn clean_line(chars: &[RichChar], fonts: &[FontInfo], scan: bool, math_font: impl Fn(&str) -> bool) -> Vec<RichChar> {
    let unspaced = unspace_letters(chars);
    // (A letter-spaced line keeps its wide letter gaps: no spaces are added back.)
    let letter_spaced = unspaced.is_some();
    let chars: &[RichChar] = unspaced.as_deref().unwrap_or(chars);
    let font_name = |c: &RichChar| fonts.get(c.font as usize).map(|f| f.name.as_str()).unwrap_or("");
    // Text set without space glyphs, words apart by a small gap only: the letter
    // spacing is the median gap between glyphs, and a gap clearly wider is a
    // word space ("significantlyto", "arc,Japan,and").
    let glyphs: Vec<&RichChar> = chars.iter().filter(|c| !c.c.is_whitespace()).collect();
    let spaces = chars.len() - glyphs.len();
    // (Only with glyph boxes of the glyphs' own widths: Latin set in a CJK font
    // has em-square boxes that overlap, and their gaps say nothing.)
    let proportional = {
        let mut widths: Vec<f32> = glyphs.iter().filter(|c| c.c.is_ascii_alphabetic()).map(|c| c.bbox.width() / c.size.max(0.1)).collect();
        widths.sort_by(f32::total_cmp);
        widths.get(widths.len() / 2).is_some_and(|&w| w < 0.75)
    };
    let letter_gap = (!scan && !letter_spaced && proportional && glyphs.len() >= 20 && spaces * 15 < glyphs.len())
        .then(|| {
            let mut gaps: Vec<f32> = glyphs.windows(2).filter(|w| (w[0].size - w[1].size).abs() < 0.1).map(|w| w[1].bbox.x0 - w[0].bbox.x1).collect();
            gaps.sort_by(f32::total_cmp);
            gaps.get(gaps.len() / 2).copied()
        })
        .flatten();
    // The gap between letters set next to each other: a space whose gap is no
    // wider is one MuPDF invented inside tracked capitals ("SU MMARY").
    let tight_gap = {
        let mut g: Vec<f32> = chars.windows(2).filter(|w| w[0].c.is_alphabetic() && w[1].c.is_alphabetic()).map(|w| w[1].bbox.x0 - w[0].bbox.x1).collect();
        g.sort_by(f32::total_cmp);
        (g.len() >= 3).then(|| g[g.len() / 2])
    };
    let mut out: Vec<RichChar> = Vec::with_capacity(chars.len());
    for (i, c) in chars.iter().enumerate() {
        let mut c = *c;
        if c.c == '\u{AD}' && drawn_soft_hyphen(out.last(), &c, chars.get(i + 1)) {
            c.c = '-';
        }
        if c.c == ' '
            && let (Some(tg), Some(a), Some(b)) = (tight_gap, i.checked_sub(1).and_then(|k| chars.get(k)), chars.get(i + 1))
            && a.c.is_alphabetic()
            && b.c.is_alphabetic()
            && b.bbox.x0 - a.bbox.x1 < tg + a.size.max(b.size) * 0.05
            && tg > a.size * 0.05
        {
            continue;
        }
        if is_zero_width(c.c) {
            continue;
        }
        // U+3000 (ideographic space) stays: it indents Japanese paragraphs.
        if is_exotic_space(c.c) && c.c != '\u{3000}' {
            c.c = ' ';
        }
        // Symbol fonts without a usable ToUnicode map: U+F020..U+F0FF.
        if ('\u{F020}'..='\u{F0FF}').contains(&c.c)
            && font_name(&c).to_ascii_lowercase().contains("symbol")
            && let Some(m) = symbol_char((c.c as u32 - 0xF000) as u8)
        {
            c.c = m;
        }
        // A math font whose ToUnicode map gives two code points for one glyph: the
        // second copy has no width. (Text fonts expand ligatures the same way,
        // "ff" into "f" and a zero-width "f": those letters are real.)
        if let Some(prev) = out.last()
            && prev.c == c.c
            && prev.font == c.font
            && c.bbox.width() < 0.01
            && !c.c.is_whitespace()
            && math_font(font_name(&c))
        {
            continue;
        }
        if c.c == ' ' {
            // A space MuPDF adds at a jump in position although the glyphs touch
            // ("( Bryan", "2008 ;"): real word spaces leave a gap.
            let invented = font_name(&c).contains("dummy");
            if invented
                && let (Some(a), Some(b)) = (out.last(), chars.get(i + 1))
                && b.bbox.x0 - a.bbox.x1 < a.size.max(b.size) * 0.08
            {
                continue;
            }
            // The font change between a digit and a Japanese character read as a
            // space ("2018 年9 月12 日"): no gap, no space.
            // (Japanese prose sets no space after a number: "1960 年" is never meant.
            // A section number at the start of the line keeps the space before its
            // title, "3-1 岩相", set wider than a font change's and not before a
            // counter: a line of justified text may open with "1960 年代" set as wide.)
            const COUNTERS: &str = "年月日時分秒個回名人本枚点号巻頁倍割度万億千百週歳才件種例代カヶヵ";
            let numbered_title = |a: &RichChar, b: &RichChar| {
                chars[..i].iter().all(|c| c.c.is_ascii_digit() || matches!(c.c, '.' | '-' | ' '))
                    && b.bbox.x0 - a.bbox.x1 >= a.size.max(b.size) * 0.4
                    && matches!(b.c, '\u{4E00}'..='\u{9FFF}' | '\u{30A1}'..='\u{30FA}')
                    && !COUNTERS.contains(b.c)
            };
            if let (Some(a), Some(b)) = (out.last(), chars.get(i + 1))
                && !scan
                && ((a.c.is_ascii_digit() && super::is_cjk(b.c) && !numbered_title(a, b))
                    || (((a.c.is_ascii_alphabetic() && super::is_cjk(b.c)) || (super::is_cjk(a.c) && b.c.is_ascii_alphanumeric())) && b.bbox.x0 - a.bbox.x1 < a.size.max(b.size) * 0.3))
            {
                continue;
            }
            // The overhang of an italic letter before a hyphen ("T -axes", "P -wave"),
            // read as a space although it is far too narrow for one.
            if let (Some(a), Some(b)) = (out.last(), chars.get(i + 1))
                && a.c.is_alphabetic()
                && matches!(b.c, '-' | '\u{2010}' | '\u{2011}')
                && b.bbox.x0 - a.bbox.x1 < a.size.max(b.size) * 0.2
            {
                continue;
            }
            // A space inside a word after a ligature that MuPDF split into letters
            // ("Th e", "fi ssure"): the letters after the first have no width, and the
            // next glyph starts where the ligature glyph ends. (A word ending in a
            // ligature has a real gap before the next word.)
            if let (Some(a), Some(b)) = (out.last(), chars[i + 1..].iter().find(|x| !x.c.is_whitespace()))
                && a.bbox.width() < 0.01
                && !a.c.is_whitespace()
                && a.c.is_alphabetic()
                && b.c.is_alphabetic()
                && b.bbox.x0 - a.bbox.x1 < a.size.max(b.size) * 0.08
            {
                continue;
            }
        } else if let (Some(lg), Some(a)) = (letter_gap, out.last())
            && a.c != ' '
            && (a.c.is_alphanumeric() || matches!(a.c, ',' | '.' | ';' | ':' | ')'))
            && (c.c.is_alphanumeric() || c.c == '(')
            && !(a.c.is_ascii_digit() && matches!(c.c, '0'..='9'))
            && c.bbox.x0 - a.bbox.x1 > lg + c.size.max(a.size) * 0.08
            && !math_font(font_name(&c))
        {
            let mut sp = c;
            sp.c = ' ';
            sp.bbox.x0 = a.bbox.x1;
            sp.bbox.x1 = c.bbox.x0;
            out.push(sp);
        } else if !scan
            && let Some(a) = out.last()
            && a.c != ' '
            && ((RELATIONS.contains(&a.c) && c.c.is_alphanumeric())
                || (a.c.is_alphanumeric() && RELATIONS.contains(&c.c))
                || (matches!(a.c, '°' | '◦' | '∘') && (c.c.is_alphanumeric() || c.c == '(')))
            && c.bbox.x0 - a.bbox.x1 >= c.size.max(a.size) * 0.12
        {
            // A word space without a space glyph beside a relation sign ("≤depth").
            let mut sp = c;
            sp.c = ' ';
            sp.bbox.x0 = a.bbox.x1;
            sp.bbox.x1 = c.bbox.x0;
            out.push(sp);
        } else if !scan
            && !letter_spaced
            && let Some(a) = out.last()
            && a.c.is_lowercase()
            // (Also before a capital, "ofFlow": a name in camel case, "McDonald",
            // "GeoJSON", has no gap at the capital.)
            && (c.c.is_lowercase() || c.c.is_uppercase())
            && a.font == c.font
            && (a.size - c.size).abs() < 0.1
            && c.bbox.x0 - a.bbox.x1 >= c.size * 0.13
            && !math_font(font_name(&c))
        {
            // A word space without a space glyph in tightly justified text.
            let mut sp = c;
            sp.c = ' ';
            sp.bbox.x0 = a.bbox.x1;
            sp.bbox.x1 = c.bbox.x0;
            out.push(sp);
        }
        out.push(c);
    }
    out
}

/// Only undecodable or private-use characters: glyphs of a badge or icon font.
/// Drop spaces between Japanese characters, which OCR engines put after
/// punctuation and around brackets ("よく、 都下", "」 『").
pub(super) fn drop_cjk_spaces(chars: Vec<RichChar>) -> Vec<RichChar> {
    if !chars.iter().any(|c| c.c == ' ') {
        return chars;
    }
    let glyph = |k: usize| chars.get(k).map(|c| c.c).filter(|c| !c.is_whitespace());
    let mut out = Vec::with_capacity(chars.len());
    for (i, c) in chars.iter().enumerate() {
        // (An ideographic space is typeset: "第一章　題名".)
        if c.c == ' ' {
            let before = (0..i).rev().find_map(glyph);
            let after = (i + 1..chars.len()).find_map(glyph);
            if before.is_some_and(super::is_cjk) && after.is_some_and(super::is_cjk) {
                continue;
            }
            // (OCR also spaces numbers from the Japanese around them: "1970 年", "第 3 表";
            // not a section number from its title, "3.2 有珠山…".)
            let section_number = chars[..i].iter().all(|c| c.c.is_ascii_digit() || matches!(c.c, '.' | '-' | ' '));
            if !section_number && ((before.is_some_and(super::is_cjk) && after.is_some_and(|a| a.is_ascii_digit())) || (before.is_some_and(|b| b.is_ascii_digit()) && after.is_some_and(super::is_cjk))) {
                continue;
            }
        }
        out.push(*c);
    }
    out
}

pub(super) fn is_junk(t: &str) -> bool {
    let mut any = false;
    for c in t.chars().filter(|c| !c.is_whitespace()) {
        any = true;
        let u = c as u32;
        if !(c == '\u{FFFD}' || (0xE000..=0xF8FF).contains(&u) || u < 0x20) {
            return false;
        }
    }
    any
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_space_between_digit_and_kanji() {
        let rc = |c: char, x0: f32, x1: f32| RichChar { c, bbox: crate::geom::RectF { x0, y0: 0.0, x1, y1: 8.0 }, origin: [x0, 6.4], size: 8.0, font: 0, bold: false, argb: 0 };
        let cs = vec![rc('8', 192.3, 196.2), rc(' ', 196.2, 198.2), rc('年', 198.2, 206.2), rc('9', 208.2, 212.2)];
        let out: String = clean_line(&cs, &[], false, |_| false).iter().map(|c| c.c).collect();
        assert_eq!(out, "8年9");
        // A section number at the line start keeps a wide space before its title ...
        let line = |s: &str, gap: f32| {
            let mut x = 0.0;
            let mut v = Vec::new();
            for c in s.chars() {
                let w = if c.is_ascii() { 4.0 } else { 8.0 };
                let w = if c == ' ' { gap } else { w };
                v.push(rc(c, x, x + w));
                x += w;
            }
            clean_line(&v, &[], false, |_| false).iter().map(|c| c.c).collect::<String>()
        };
        assert_eq!(line("3-1 岩相", 4.0), "3-1 岩相");
        assert_eq!(line("2 方法", 4.0), "2 方法");
        // ... not a narrow one, not before a counter, not inside the line.
        assert_eq!(line("3-1 岩相", 2.0), "3-1岩相");
        assert_eq!(line("1960 年代", 6.0), "1960年代");
        assert_eq!(line("13 日に", 4.0), "13日に");
        assert_eq!(line("図 1 方法", 4.0), "図 1方法");
    }

    #[test]
    fn ruby_above_a_line() {
        let rc = |c: char, x0: f32, y0: f32, size: f32| RichChar { c, bbox: crate::geom::RectF { x0, y0, x1: x0 + size, y1: y0 + size }, origin: [x0, y0 + size * 0.88], size, font: 0, bold: false, argb: 0 };
        let base = vec![rc('漢', 0.0, 10.0, 10.0), rc('字', 10.0, 10.0, 10.0), rc('の', 20.0, 10.0, 10.0), rc('例', 30.0, 10.0, 10.0)];
        assert!(without_ruby(&base).is_none());
        let mut with = base.clone();
        with.insert(1, rc('か', 2.0, 4.0, 5.0));
        with.insert(2, rc('ん', 7.0, 4.0, 5.0));
        let kept: String = without_ruby(&with).unwrap().iter().map(|c| c.c).collect();
        assert_eq!(kept, "漢字の例");
    }

    #[test]
    fn symbol() {
        assert_eq!(symbol_char(0x62), Some('β'));
        assert_eq!(symbol_char(0xB0), Some('°'));
        assert_eq!(symbol_char(0xB1), Some('±'));
        assert_eq!(symbol_char(0x7E), Some('∼'));
        assert_eq!(symbol_char(0xE5), Some('∑'));
        assert!(is_junk("\u{FFFD} \u{FFFD}"));
        assert!(!is_junk("a\u{FFFD}"));
    }

    fn glyph(c: char, x0: f32, x1: f32) -> RichChar {
        RichChar { c, bbox: crate::geom::RectF { x0, y0: 0.0, x1, y1: 10.0 }, origin: [x0, 8.0], size: 10.0, font: 0, bold: false, argb: 0 }
    }

    fn text(chars: &[RichChar]) -> String {
        clean_line(chars, &[], false, |_| false).iter().map(|c| c.c).collect()
    }

    /// Glyphs of `t`, 5 pt each, with `gaps` (index of the glyph, extra room before it).
    fn set(t: &str, gaps: &[(usize, f32)]) -> Vec<RichChar> {
        let mut x = 0.0;
        t.chars()
            .enumerate()
            .map(|(i, c)| {
                x += gaps.iter().find(|g| g.0 == i).map_or(0.0, |g| g.1);
                let g = glyph(c, x, x + 5.0);
                x += 5.0;
                g
            })
            .collect()
    }

    #[test]
    fn a_word_space_without_a_space_glyph_before_a_capital() {
        // Tight justified text without space glyphs: 1.4 pt (0.14 em) between words.
        assert_eq!(text(&set("ModelsofFlow", &[(6, 1.4), (8, 1.4)])), "Models of Flow");
        // Names in camel case have no gap at the capital.
        assert_eq!(text(&set("McDonald and GeoJSON", &[])), "McDonald and GeoJSON");
        // Kerning is far narrower than a word space.
        assert_eq!(text(&set("McDonald", &[(2, 0.3)])), "McDonald");
    }

    #[test]
    fn soft_hyphens_inside_a_line() {
        // Drawn: the next glyph starts where the hyphen ends ("10­20 ka").
        let mut v = set("10\u{AD}20", &[]);
        v[2].bbox.x1 = v[2].bbox.x0 + 3.0;
        for c in &mut v[3..] {
            c.bbox.x0 -= 2.0;
            c.bbox.x1 -= 2.0;
        }
        assert_eq!(text(&v), "10-20");
        // Taking no room: a mark the publisher left before a word, dropped later.
        let mut v = set("x \u{AD}105", &[]);
        for c in &mut v[3..] {
            c.bbox.x0 -= 5.0;
            c.bbox.x1 -= 5.0;
        }
        assert_eq!(text(&v), "x \u{AD}105");
        let mut v = set("inter\u{AD}val", &[]);
        for c in &mut v[6..] {
            c.bbox.x0 -= 5.0;
            c.bbox.x1 -= 5.0;
        }
        assert_eq!(text(&v), "inter\u{AD}val");
    }

    #[test]
    fn no_space_inside_a_word_after_a_split_ligature() {
        // "Th" is one glyph that MuPDF split into "T" and an "h" without width, and
        // it added a space inside the glyph.
        let inside = [glyph('T', 0.0, 10.7), glyph('h', 10.7, 10.7), glyph(' ', 5.3, 7.6), glyph('e', 10.6, 15.0)];
        assert_eq!(text(&inside), "The");
        // A word that ends in a ligature has a real gap before the next word.
        let word_end = [glyph('f', 0.0, 3.0), glyph('f', 3.0, 3.0), glyph(' ', 3.0, 5.3), glyph('a', 5.5, 10.0)];
        assert_eq!(text(&word_end), "ff a");
    }
}
