//! The accurate OCR: Stockmark-OCR (stockmark/Stockmark-OCR, Apache-2.0), a 0.8B
//! vision-language model run in llama.cpp, together with NDLOCR-Lite.
//!
//! The model reads a page into blocks (class, box, text, reading order): paragraphs,
//! headings, captions, not lines. It reads Japanese and English more accurately than
//! NDLOCR-Lite, but the rest of StrataPDF (selection, search, the searchable PDF, the
//! reflow) works on lines with their boxes. So NDLOCR-Lite reads the page too, and the
//! text of each block is cut into the NDLOCR lines inside its box, by aligning the two
//! readings character by character ([`merge`]). The lines keep NDLOCR's boxes, classes
//! and regions and take the model's text.
//!
//! Now and then the model leaves out the end of a paragraph or repeats itself. A line the
//! model left out keeps NDLOCR's text, and when it left out two or more lines, or did not
//! finish, the page is read again from a slightly smaller image, which in tests brought the
//! text back. Figures, tables and display formulas keep NDLOCR's reading.

use serde::{Deserialize, Serialize};

use crate::{LineKind, OcrError, OcrLine, OcrPage, OcrRegion, RegionKind};

#[cfg(feature = "stockmark")]
mod llm;
#[cfg(feature = "stockmark")]
pub use llm::StockmarkOcr;

/// Name of the engine in OCR records. Bump the revision when the merge changes what a
/// page reads as.
pub const ENGINE: &str = "Stockmark-OCR Q8_0 + NDLOCR-Lite 2.0.0 r1";

/// Id of the model set (see [`crate::models`]).
pub const SET_ID: &str = "stockmark-ocr-q8";
pub const MODEL_FILE: &str = "Stockmark-OCR-Q8_0.gguf";
pub const MMPROJ_FILE: &str = "mmproj-Stockmark-OCR-F16.gguf";

/// Whether an OCR record was read by some version of this engine.
pub fn is_stockmark(engine: &str) -> bool {
    engine.starts_with("Stockmark-OCR")
}

/// Whether this build can run the model.
pub const AVAILABLE: bool = cfg!(feature = "stockmark");

/// The model reads pages at its training resolution (Qwen's smart_resize: sides
/// multiples of 32, 2.5–3.6 megapixels, about 3,500 image tokens) ...
pub const MAX_PIXELS: f64 = 3_600_000.0;
/// ... and a page it left text out of a little smaller, which in tests brought it back.
pub const RETRY_PIXELS: f64 = 3_000_000.0;

/// One block of the model's output, its box in the pixels of the page image.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Block {
    pub class: String,
    pub bbox: [f32; 4],
    pub contents: String,
}

impl Block {
    /// A block of running text (not a figure, table or display formula).
    fn is_text(&self) -> bool {
        !matches!(self.class.as_str(), "figure" | "table" | "formula") && !self.contents.trim().is_empty()
    }
}

/// The blocks of the model's JSON output (`{"page": [{class, bbox, contents, order}]}`),
/// boxes scaled from 0–1000 to a `width` × `height` image, in reading order. Output cut
/// off (a repeating model stopped, or the token limit) gives the blocks completed before.
pub fn parse(raw: &str, width: f32, height: f32) -> Vec<Block> {
    let objects: Vec<serde_json::Value> = match serde_json::from_str::<serde_json::Value>(raw) {
        Ok(v) => v.get("page").and_then(|p| p.as_array()).cloned().unwrap_or_default(),
        Err(_) => salvage(raw),
    };
    let mut blocks: Vec<(f64, usize, Block)> = Vec::new();
    for (i, o) in objects.iter().enumerate() {
        let Some(b) = o.get("bbox").and_then(|b| b.as_array()).filter(|b| b.len() == 4) else { continue };
        let n: Vec<f32> = b.iter().map(|v| v.as_f64().unwrap_or(0.0) as f32).collect();
        let bbox = [n[0] * width / 1000.0, n[1] * height / 1000.0, n[2] * width / 1000.0, n[3] * height / 1000.0];
        let class = o.get("class").and_then(|c| c.as_str()).unwrap_or("text").to_string();
        let contents = o.get("contents").and_then(|c| c.as_str()).unwrap_or("").to_string();
        let order = o.get("order").and_then(|v| v.as_f64()).unwrap_or(i as f64);
        blocks.push((order, i, Block { class, bbox, contents }));
    }
    blocks.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    blocks.into_iter().map(|(_, _, b)| b).collect()
}

/// The complete objects of the "page" array of output that was cut off.
fn salvage(raw: &str) -> Vec<serde_json::Value> {
    let Some(start) = raw.find("\"page\"").and_then(|p| raw[p..].find('[').map(|q| p + q + 1)) else { return Vec::new() };
    let bytes = raw.as_bytes();
    let mut out = Vec::new();
    let mut i = start;
    while i < bytes.len() {
        match bytes[i] {
            b'{' => {
                let (mut depth, mut in_str, mut esc, mut end) = (0i32, false, false, None);
                for (k, &c) in bytes.iter().enumerate().skip(i) {
                    if in_str {
                        match (esc, c) {
                            (true, _) => esc = false,
                            (false, b'\\') => esc = true,
                            (false, b'"') => in_str = false,
                            _ => {}
                        }
                        continue;
                    }
                    match c {
                        b'"' => in_str = true,
                        b'{' => depth += 1,
                        b'}' => {
                            depth -= 1;
                            if depth == 0 {
                                end = Some(k);
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                let Some(end) = end else { break };
                match serde_json::from_str(&raw[i..=end]) {
                    Ok(v) => out.push(v),
                    Err(_) => break,
                }
                i = end + 1;
            }
            b']' => break,
            _ => i += 1,
        }
    }
    out
}

/// One reading of a page by the model.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Reading {
    pub blocks: Vec<Block>,
    /// The output ended by itself (not cut off by a loop or the token limit).
    pub complete: bool,
    pub looped: bool,
}

/// A page read by the model (`read(max_pixels)`) put on NDLOCR's lines (`ndl`): read at
/// [`MAX_PIXELS`], and again at [`RETRY_PIXELS`] when the reading looped, was cut off
/// or left out two or more lines, keeping the one that left out fewer. Also returns the
/// readings.
pub fn read_page(ndl: &OcrPage, read: &mut dyn FnMut(f64) -> Result<Reading, OcrError>) -> Result<(OcrPage, Vec<Reading>), OcrError> {
    let first = read(MAX_PIXELS)?;
    let mut best = merge(ndl, &first.blocks);
    let retry = first.looped || !first.complete || best.missing >= 2;
    let mut readings = vec![first];
    if retry {
        match read(RETRY_PIXELS) {
            Ok(second) => {
                let again = merge(ndl, &second.blocks);
                log::debug!("Stockmark-OCR read again: {} → {} lines missing", best.missing, again.missing);
                if again.missing < best.missing || (again.missing == best.missing && second.complete && !readings[0].complete) {
                    best = again;
                }
                readings.push(second);
            }
            Err(e) => log::warn!("Stockmark-OCR, reading again: {e}"),
        }
    }
    Ok((best.page, readings))
}

// ------------------------------------------------------------------ text

/// The text of a block as plain characters: inline formulas (`\( … \)`, `\[ … \]`) in
/// LaTeX become the characters they stand for (`\(\mathrm{SiO}_{2}\)` → "SiO₂").
pub fn plain_text(t: &str) -> String {
    let mut out = String::with_capacity(t.len());
    let mut rest = t;
    loop {
        let start = [("\\(", "\\)"), ("\\[", "\\]")].iter().filter_map(|(o, c)| rest.find(o).map(|i| (i, *c))).min_by_key(|x| x.0);
        let Some((i, close)) = start else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..i]);
        let after = &rest[i + 2..];
        match after.find(close) {
            Some(j) => {
                out.push_str(&tex_text(&after[..j]));
                rest = &after[j + 2..];
            }
            None => {
                out.push_str(&tex_text(after));
                break;
            }
        }
    }
    out
}

fn tex_symbol(name: &str) -> Option<&'static str> {
    Some(match name {
        "cup" => "∪",
        "cap" => "∩",
        "in" => "∈",
        "rightarrow" | "to" => "→",
        "leftarrow" => "←",
        "Rightarrow" => "⇒",
        "leftrightarrow" => "↔",
        "dots" | "ldots" | "cdots" => "…",
        "sim" => "~",
        "le" | "leq" => "≤",
        "ge" | "geq" => "≥",
        "times" => "×",
        "div" => "÷",
        "pm" => "±",
        "mp" => "∓",
        "circ" | "degree" => "°",
        "approx" => "≈",
        "simeq" => "≃",
        "propto" => "∝",
        "neq" | "ne" => "≠",
        "equiv" => "≡",
        "infty" => "∞",
        "partial" => "∂",
        "nabla" => "∇",
        "sum" => "∑",
        "prod" => "∏",
        "int" => "∫",
        "sqrt" => "√",
        "cdot" => "·",
        "bullet" => "•",
        "prime" => "′",
        "%" => "%",
        "alpha" => "α",
        "beta" => "β",
        "gamma" => "γ",
        "Gamma" => "Γ",
        "delta" => "δ",
        "Delta" => "Δ",
        "epsilon" | "varepsilon" => "ε",
        "zeta" => "ζ",
        "eta" => "η",
        "theta" | "vartheta" => "θ",
        "Theta" => "Θ",
        "iota" => "ι",
        "kappa" => "κ",
        "lambda" => "λ",
        "Lambda" => "Λ",
        "mu" => "μ",
        "nu" => "ν",
        "xi" => "ξ",
        "Xi" => "Ξ",
        "pi" => "π",
        "Pi" => "Π",
        "rho" => "ρ",
        "sigma" => "σ",
        "Sigma" => "Σ",
        "tau" => "τ",
        "upsilon" => "υ",
        "phi" | "varphi" => "φ",
        "Phi" => "Φ",
        "chi" => "χ",
        "psi" => "ψ",
        "Psi" => "Ψ",
        "omega" => "ω",
        "Omega" => "Ω",
        "langle" => "⟨",
        "rangle" => "⟩",
        "AA" | "angstrom" => "Å",
        "Box" | "square" => "□",
        "blacksquare" | "qed" => "■",
        "triangle" => "△",
        "star" => "⋆",
        "ast" => "∗",
        "dagger" => "†",
        "ddagger" => "‡",
        "S" => "§",
        "lt" => "<",
        "gt" => ">",
        "mid" | "vert" => "|",
        "parallel" => "∥",
        "perp" => "⊥",
        "angle" => "∠",
        "forall" => "∀",
        "exists" => "∃",
        "notin" => "∉",
        "subset" => "⊂",
        "supset" => "⊃",
        "subseteq" => "⊆",
        "supseteq" => "⊇",
        "emptyset" | "varnothing" => "∅",
        "cong" => "≅",
        "ll" => "≪",
        "gg" => "≫",
        "ell" => "ℓ",
        "hbar" => "ℏ",
        "uparrow" => "↑",
        "downarrow" => "↓",
        "longrightarrow" => "⟶",
        "Leftrightarrow" => "⇔",
        "therefore" => "∴",
        "because" => "∵",
        "oplus" => "⊕",
        "otimes" => "⊗",
        "odot" => "⊙",
        "wedge" | "land" => "∧",
        "vee" | "lor" => "∨",
        "neg" | "lnot" => "¬",
        "lbrace" => "{",
        "rbrace" => "}",
        "backslash" => "\\",
        "colon" => ":",
        _ => return None,
    })
}

/// Commands that only style or space what follows.
fn tex_silent(name: &str) -> bool {
    matches!(
        name,
        "mathrm" | "mathbf" | "mathit" | "mathsf" | "mathtt" | "mathcal" | "mathbb" | "boldsymbol" | "bm" | "text" | "textrm" | "textbf"
            | "textit" | "operatorname" | "textstyle" | "displaystyle" | "scriptstyle" | "rm" | "it" | "bf" | "left" | "right" | "big"
            | "Big" | "bigl" | "bigr" | "quad" | "qquad" | "mathrel" | "mathop" | "limits" | "nolimits"
    )
}

fn script_char(c: char, sup: bool) -> Option<char> {
    let (digits, plus, minus, eq, lp, rp) = if sup {
        ("⁰¹²³⁴⁵⁶⁷⁸⁹", '⁺', '⁻', '⁼', '⁽', '⁾')
    } else {
        ("₀₁₂₃₄₅₆₇₈₉", '₊', '₋', '₌', '₍', '₎')
    };
    Some(match c {
        '0'..='9' => digits.chars().nth(c as usize - '0' as usize)?,
        '+' => plus,
        '-' | '−' => minus,
        '=' => eq,
        '(' => lp,
        ')' => rp,
        'n' if sup => 'ⁿ',
        'i' if sup => 'ⁱ',
        _ => return None,
    })
}

/// LaTeX math as plain characters.
fn tex_text(s: &str) -> String {
    let c: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    // One argument: a braced group, a command or a single character; (text, next index).
    fn group(c: &[char], mut i: usize) -> (String, usize) {
        while i < c.len() && c[i] == ' ' {
            i += 1;
        }
        if i >= c.len() {
            return (String::new(), i);
        }
        if c[i] == '{' {
            let mut depth = 0;
            for k in i..c.len() {
                match c[k] {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            return (tex_text(&c[i + 1..k].iter().collect::<String>()), k + 1);
                        }
                    }
                    _ => {}
                }
            }
            return (tex_text(&c[i + 1..].iter().collect::<String>()), c.len());
        }
        if c[i] == '\\' {
            let mut k = i + 1;
            while k < c.len() && c[k].is_ascii_alphabetic() {
                k += 1;
            }
            let k = if k == i + 1 { (i + 2).min(c.len()) } else { k };
            return (tex_text(&c[i..k].iter().collect::<String>()), k);
        }
        (c[i].to_string(), i + 1)
    }
    while i < c.len() {
        match c[i] {
            '\\' => {
                let mut k = i + 1;
                while k < c.len() && c[k].is_ascii_alphabetic() {
                    k += 1;
                }
                if k == i + 1 {
                    // A backslash and one other character: spacing, or an escaped character.
                    if let Some(&x) = c.get(i + 1)
                        && !matches!(x, ',' | ';' | ':' | '!' | ' ')
                    {
                        out.push(x);
                    }
                    i += 2;
                    continue;
                }
                let name: String = c[i + 1..k].iter().collect();
                if let Some(sym) = tex_symbol(&name) {
                    out.push_str(sym);
                } else if name == "frac" {
                    let (a, j) = group(&c, k);
                    let (b, j) = group(&c, j);
                    out.push_str(&format!("{a}/{b}"));
                    i = j;
                    continue;
                } else if !tex_silent(&name) {
                    // \log, \sin, \exp: the name as written.
                    out.push_str(&name);
                }
                i = k;
            }
            '^' | '_' => {
                let (g, j) = group(&c, i + 1);
                let scripted: Option<String> = g.chars().map(|x| script_char(x, c[i] == '^')).collect();
                out.push_str(&scripted.unwrap_or(g));
                i = j;
            }
            '{' | '}' => i += 1,
            '~' => {
                out.push(' ');
                i += 1;
            }
            x => {
                out.push(x);
                i += 1;
            }
        }
    }
    out
}

/// A character as compared between the two readings: full-width forms, script digits,
/// dashes and quotes folded, lower case.
fn fold(c: char) -> char {
    let c = match c {
        '\u{FF01}'..='\u{FF5E}' => char::from_u32(c as u32 - 0xFEE0).unwrap_or(c),
        '\u{3000}' => ' ',
        '‐' | '‑' | '‒' | '–' | '—' | '―' | '−' | '₋' | '⁻' | 'ー' | '─' => '-',
        '“' | '”' | '″' => '"',
        '‘' | '’' | '′' => '\'',
        '、' => ',',
        '。' => '.',
        '⁰' | '₀' => '0',
        '¹' | '₁' => '1',
        '²' | '₂' => '2',
        '³' | '₃' => '3',
        '⁴' | '₄' => '4',
        '⁵' | '₅' => '5',
        '⁶' | '₆' => '6',
        '⁷' | '₇' => '7',
        '⁸' | '₈' => '8',
        '⁹' | '₉' => '9',
        _ => c,
    };
    c.to_lowercase().next().unwrap_or(c)
}

fn folded(s: &str) -> Vec<char> {
    s.chars().filter(|c| !c.is_whitespace()).map(fold).collect()
}

// ------------------------------------------------------------------ alignment

/// For each character of `b`, the character of `a` it lines up with (`None` where `b`
/// has a character `a` lacks). `None` for inputs too long to align (the table grows as
/// their product).
///
/// Gaps cost more to open than to extend (Gotoh), so that a run of text one side lacks
/// stays in one piece instead of being lined up with scattered characters; and `b`'s
/// characters cost less where `a` is at a line break (`breaks[i]`: before `a[i]`, or at
/// its end), so that text the lines lack falls between them, not inside one.
fn align(a: &[char], b: &[char], breaks: &[bool]) -> Option<Vec<Option<usize>>> {
    const SUB: u32 = 4;
    const OPEN: u32 = 6;
    const EXTEND: u32 = 2;
    const OPEN_AT_BREAK: u32 = 2;
    const EXTEND_AT_BREAK: u32 = 1;
    const INF: u32 = u32::MAX / 4;
    let (n, m) = (a.len(), b.len());
    if n.saturating_mul(m) > 8_000_000 {
        return None;
    }
    let ins = |i: usize| if breaks.get(i).copied().unwrap_or(true) { (OPEN_AT_BREAK, EXTEND_AT_BREAK) } else { (OPEN, EXTEND) };
    // States: 0 = a[i-1] with b[j-1], 1 = a[i-1] left out, 2 = b[j-1] left out. Per cell
    // the state each came from, two bits each.
    let mut from = vec![0u8; (n + 1) * (m + 1)];
    let best = |v: [u32; 3]| -> (u32, u8) {
        let mut k = 0;
        for s in 1..3 {
            if v[s] < v[k] {
                k = s;
            }
        }
        (v[k], k as u8)
    };
    let mut prev = vec![[INF; 3]; m + 1];
    let mut cur = vec![[INF; 3]; m + 1];
    prev[0] = [0, INF, INF];
    let (o, e) = ins(0);
    for j in 1..=m {
        prev[j] = [INF, INF, o + (j as u32 - 1) * e];
        from[j] = 2 << 4;
    }
    for i in 1..=n {
        let (o, e) = ins(i);
        cur[0] = [INF, OPEN + (i as u32 - 1) * EXTEND, INF];
        from[i * (m + 1)] = 1 << 2;
        for j in 1..=m {
            let d = prev[j - 1];
            let (vm, fm) = best(d);
            let u = prev[j];
            let (vx, fx) = best([u[0] + OPEN, u[1] + EXTEND, u[2] + OPEN]);
            let l = cur[j - 1];
            let (vy, fy) = best([l[0] + o, l[1] + o, l[2] + e]);
            cur[j] = [vm + if a[i - 1] == b[j - 1] { 0 } else { SUB }, vx, vy];
            from[i * (m + 1) + j] = fm | fx << 2 | fy << 4;
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    let mut out = vec![None; m];
    let (mut i, mut j) = (n, m);
    let mut state = best(prev[m]).1;
    while i > 0 || j > 0 {
        let f = from[i * (m + 1) + j];
        let came = (f >> (2 * state)) & 3;
        match state {
            0 => {
                out[j - 1] = Some(i - 1);
                i -= 1;
                j -= 1;
            }
            1 => i -= 1,
            _ => j -= 1,
        }
        state = came;
    }
    Some(out)
}

/// The least edit distance between `line` and any stretch of `text`, as the share of
/// `line` that is found there (1 = all of it).
fn found_in(line: &[char], text: &[char]) -> f32 {
    if line.is_empty() {
        return 1.0;
    }
    if line.len().saturating_mul(text.len()) > 20_000_000 {
        return 1.0;
    }
    // Rows over `line`, columns over `text`; starting and ending anywhere in `text` is free.
    let mut prev = vec![0u32; text.len() + 1];
    let mut cur = vec![0u32; text.len() + 1];
    for (i, &lc) in line.iter().enumerate() {
        cur[0] = i as u32 + 1;
        for (j, &tc) in text.iter().enumerate() {
            cur[j + 1] = (prev[j] + u32::from(lc != tc)).min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    let best = prev.iter().copied().min().unwrap_or(line.len() as u32);
    1.0 - best as f32 / line.len() as f32
}

/// Characters that close what comes before them: a stray one between two lines belongs
/// to the end of the first.
fn closes(c: char) -> bool {
    matches!(c, '.' | ',' | ':' | ';' | '!' | '?' | ')' | ']' | '}' | '"' | '\'' | '%') || "。．、，：；！？）」』】〕〉》”’・…".contains(c)
}

/// Unmatched characters of the model's text between two lines (or before the first, after
/// the last) that still go with a line: no more than this. A longer run is text of lines
/// NDLOCR has elsewhere (or not at all) and is left out.
const STRAY: usize = 2;
/// Characters of NDLOCR's line at its start or end that the model's text lacks: this many
/// or more stay (the line reaches into the next block, or the model dropped a number).
const EDGE: usize = 2;

/// The text of a block cut into the lines it covers: per line its part (`None` when no
/// character fell to it) and the share of the line's characters the part matches.
fn split(lines: &[&str], text: &str) -> Vec<(Option<String>, f32)> {
    // Characters of the lines (spaces left out): folded, the line, the byte range in it.
    let mut a: Vec<char> = Vec::new();
    let mut owner_a: Vec<usize> = Vec::new();
    let mut at_a: Vec<(usize, usize)> = Vec::new();
    for (k, l) in lines.iter().enumerate() {
        for (i, c) in l.char_indices().filter(|(_, c)| !c.is_whitespace()) {
            a.push(fold(c));
            owner_a.push(k);
            at_a.push((i, i + c.len_utf8()));
        }
    }
    // Characters of the block's text (spaces left out), each with its byte range.
    let spans: Vec<(usize, usize)> = text.char_indices().filter(|(_, c)| !c.is_whitespace()).map(|(i, c)| (i, i + c.len_utf8())).collect();
    let b: Vec<char> = text.chars().filter(|c| !c.is_whitespace()).map(fold).collect();
    let orig_b: Vec<char> = text.chars().filter(|c| !c.is_whitespace()).collect();
    let mut out = vec![(None, 0.0f32); lines.len()];
    if b.is_empty() || a.is_empty() {
        return out;
    }
    let len_a = |k: usize| owner_a.iter().filter(|&&o| o == k).count();
    let breaks: Vec<bool> = (0..=a.len()).map(|i| i == 0 || i == a.len() || owner_a[i - 1] != owner_a[i]).collect();
    let Some(map) = align(&a, &b, &breaks) else {
        // Too long to align: share the text in proportion to the lines' lengths.
        let total = a.len() as f32;
        let mut s = 0;
        let mut acc = 0;
        for (k, o) in out.iter_mut().enumerate() {
            acc += len_a(k);
            let e = (((acc as f32 / total) * b.len() as f32).round() as usize).min(b.len());
            if e > s {
                o.0 = Some(text[spans[s].0..spans[e - 1].1].to_string());
            }
            o.1 = 1.0;
            s = e;
        }
        return out;
    };
    // The characters of the text that line up with each line (in order: the alignment is
    // monotonic), as a range of the text.
    let mut range: Vec<Option<(usize, usize)>> = vec![None; lines.len()];
    let mut matched = vec![0usize; lines.len()];
    for (j, m) in map.iter().enumerate() {
        let Some(i) = *m else { continue };
        let k = owner_a[i];
        range[k] = Some(range[k].map_or((j, j), |(s, _)| (s, j)));
        if a[i] == b[j] {
            matched[k] += 1;
        }
    }
    // Stray characters between the lines that line up: a few go with a line.
    let anchored: Vec<usize> = (0..lines.len()).filter(|&k| range[k].is_some()).collect();
    for w in 0..=anchored.len() {
        let prev = w.checked_sub(1).map(|x| anchored[x]);
        let next = anchored.get(w).copied();
        let from = prev.map_or(0, |k| range[k].unwrap().1 + 1);
        let to = next.map_or(b.len(), |k| range[k].unwrap().0);
        if to <= from || to - from > STRAY {
            continue;
        }
        for (j, &c) in orig_b.iter().enumerate().take(to).skip(from) {
            let k = match (prev, next) {
                (Some(p), Some(n)) => if closes(c) { p } else { n },
                (Some(p), None) => p,
                (None, Some(n)) => n,
                (None, None) => unreachable!(),
            };
            let r = range[k].as_mut().unwrap();
            r.0 = r.0.min(j);
            r.1 = r.1.max(j);
        }
    }
    for k in 0..lines.len() {
        let n = len_a(k);
        out[k].1 = if n == 0 { 1.0 } else { matched[k] as f32 / n as f32 };
        let Some((s, e)) = range[k] else { continue };
        let mut part = text[spans[s].0..spans[e].1].to_string();
        // NDLOCR's characters at the ends of the line that nothing lines up with.
        let idx: Vec<usize> = (0..a.len()).filter(|&i| owner_a[i] == k).collect();
        let used: Vec<usize> = map.iter().flatten().copied().filter(|&i| owner_a[i] == k).collect();
        if let (Some(&first), Some(&last), Some(&lo), Some(&hi)) = (idx.first(), idx.last(), used.iter().min(), used.iter().max()) {
            let line = lines[k];
            if lo - first >= EDGE {
                part = format!("{}{part}", &line[..at_a[lo].0]);
            }
            if last - hi >= EDGE {
                part.push_str(&line[at_a[hi].1..]);
            }
        }
        out[k].0 = Some(part);
    }
    out
}

// ------------------------------------------------------------------ merge

/// The two readings of a page put together.
pub struct Merged {
    pub page: OcrPage,
    /// Lines of running text NDLOCR found that the model's text does not have: the model
    /// left something out.
    pub missing: usize,
}

fn center(b: &[f32; 4]) -> (f32, f32) {
    ((b[0] + b[2]) / 2.0, (b[1] + b[3]) / 2.0)
}

fn inside(p: (f32, f32), b: &[f32; 4], margin: f32) -> bool {
    p.0 >= b[0] - margin && p.0 <= b[2] + margin && p.1 >= b[1] - margin && p.1 <= b[3] + margin
}

/// How much of `b` one of NDLOCR's lines runs through, at most: the share of its length
/// along the line times the share of the line's thickness (or the block's, if thinner)
/// inside it. (The model's boxes are looser than the lines.)
fn covered(b: &[f32; 4], lines: &[OcrLine]) -> f32 {
    lines
        .iter()
        .map(|l| {
            let ox = (b[2].min(l.bbox[2]) - b[0].max(l.bbox[0])).max(0.0);
            let oy = (b[3].min(l.bbox[3]) - b[1].max(l.bbox[1])).max(0.0);
            let (bw, bh) = ((b[2] - b[0]).max(1.0), (b[3] - b[1]).max(1.0));
            let (lw, lh) = ((l.bbox[2] - l.bbox[0]).max(1.0), (l.bbox[3] - l.bbox[1]).max(1.0));
            if l.vertical { oy / bh * ox / bw.min(lw) } else { ox / bw * oy / bh.min(lh) }
        })
        .fold(0.0, f32::max)
}

fn area(b: &[f32; 4]) -> f32 {
    (b[2] - b[0]).max(0.0) * (b[3] - b[1]).max(0.0)
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32, 0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF)
}

/// Lines for a block NDLOCR found no line in: its text spread evenly over lines as many
/// as the block's height (width, set vertically) holds at the page's type size.
fn new_lines(b: &Block, text: &str, size: f32, page_vertical: bool) -> Vec<OcrLine> {
    let [x0, y0, x1, y1] = b.bbox;
    let (w, h) = ((x1 - x0).max(1.0), (y1 - y0).max(1.0));
    let chars: Vec<char> = text.chars().collect();
    let cjk = chars.iter().filter(|c| is_cjk(**c)).count() * 2 > chars.len();
    let vertical = if page_vertical { cjk && h > w * 0.8 } else { cjk && h > w * 3.0 };
    let size = if size > 0.0 { size } else { (w * h / chars.len().max(1) as f32 / 1.6).sqrt().max(4.0) };
    let across = if vertical { w } else { h };
    let n = ((across / (size * 1.45)).round() as usize).clamp(1, chars.len().max(1));
    let kind = match b.class.as_str() {
        "title" => LineKind::Title,
        "caption" => LineKind::Caption,
        _ => LineKind::Main,
    };
    (0..n)
        .filter_map(|k| {
            let (s, e) = (chars.len() * k / n, chars.len() * (k + 1) / n);
            let t: String = chars[s..e].iter().collect::<String>().trim().to_string();
            if t.is_empty() {
                return None;
            }
            let bbox = if vertical {
                // Columns run right to left.
                let step = w / n as f32;
                [x1 - step * (k + 1) as f32, y0, x1 - step * k as f32, y1]
            } else {
                let step = h / n as f32;
                [x0, y0 + step * k as f32, x1, y0 + step * (k + 1) as f32]
            };
            Some(OcrLine { bbox, text: t, vertical, kind, conf: 0.5, block: None, turn: 0 })
        })
        .collect()
}

/// NDLOCR's lines with the model's text. `ndl` and `blocks` are in the pixels of one page
/// image.
pub fn merge(ndl: &OcrPage, blocks: &[Block]) -> Merged {
    let margin = 0.004 * ndl.width.max(ndl.height) as f32;
    let texts: Vec<(usize, &Block)> = blocks.iter().enumerate().filter(|(_, b)| b.is_text()).collect();
    let others: Vec<&Block> = blocks.iter().filter(|b| !b.is_text()).collect();
    // Each line goes to the smallest text block over its centre.
    let owner: Vec<Option<usize>> = ndl
        .lines
        .iter()
        .map(|l| {
            let c = center(&l.bbox);
            texts.iter().filter(|(_, b)| inside(c, &b.bbox, margin)).min_by(|x, y| area(&x.1.bbox).total_cmp(&area(&y.1.bbox))).map(|(i, _)| *i)
        })
        .collect();
    let mut sizes: Vec<f32> = ndl.lines.iter().map(|l| if l.vertical { l.bbox[2] - l.bbox[0] } else { l.bbox[3] - l.bbox[1] }).collect();
    sizes.sort_by(f32::total_cmp);
    let type_size = sizes.get(sizes.len() / 2).copied().unwrap_or(0.0);

    let mut lines = ndl.lines.clone();
    let mut coverage = vec![1.0f32; lines.len()];
    let mut regions = ndl.regions.clone();
    // Lines for blocks NDLOCR has no line in, each after the line it follows in reading order.
    let mut added: Vec<(Option<usize>, Vec<OcrLine>)> = Vec::new();
    let mut last_line: Option<usize> = None;
    for (bi, b) in &texts {
        let members: Vec<usize> = (0..lines.len()).filter(|&i| owner[i] == Some(*bi)).collect();
        let text = plain_text(&b.contents);
        if members.is_empty() {
            // A block over part of NDLOCR's lines (a reference number the model read on
            // its own) is in those lines already.
            if covered(&b.bbox, &ndl.lines) >= 0.5 {
                continue;
            }
            let new = new_lines(b, &text, type_size, ndl.vertical);
            if !new.is_empty() {
                added.push((last_line, new));
            }
            continue;
        }
        last_line = members.iter().copied().max().max(last_line);
        let ndl_texts: Vec<&str> = members.iter().map(|&i| ndl.lines[i].text.as_str()).collect();
        let parts = split(&ndl_texts, &text);
        for (k, &i) in members.iter().enumerate() {
            let (part, cov) = &parts[k];
            coverage[i] = *cov;
            let line_len = folded(&ndl.lines[i].text).len();
            let Some(part) = part.as_deref().map(str::trim).filter(|p| !p.is_empty()) else { continue };
            // Little of the line, and short of it: the model left the line out and its
            // neighbours' characters strayed in. Keep NDLOCR's text.
            if *cov < 0.5 && folded(part).len() * 2 < line_len {
                continue;
            }
            let mut t = part.to_string();
            // A word broken at the end of the line keeps its hyphen, for the reflow to join.
            let next_lower = parts.get(k + 1).and_then(|p| p.0.as_deref()).and_then(|p| p.trim_start().chars().next()).is_some_and(char::is_lowercase);
            if ndl.lines[i].text.trim_end().ends_with('-') && !t.ends_with('-') && next_lower {
                t.push('-');
            }
            lines[i].text = t;
        }
        // The model's classes where NDLOCR's are plain.
        for &i in &members {
            let l = &mut lines[i];
            match (b.class.as_str(), l.kind) {
                ("title", LineKind::Main) => l.kind = LineKind::Title,
                ("caption", LineKind::Main) => l.kind = LineKind::Caption,
                _ => {}
            }
        }
        let region = match b.class.as_str() {
            "page_header" => Some(RegionKind::Header),
            "page_footer" | "page_number" => Some(RegionKind::Folio),
            _ => None,
        };
        if let Some(kind) = region {
            let covered = members.iter().all(|&i| regions.iter().any(|r| matches!(r.kind, RegionKind::Header | RegionKind::Folio) && inside(center(&lines[i].bbox), &r.bbox, 0.0)));
            if !covered {
                regions.push(OcrRegion { bbox: b.bbox, kind, conf: 1.0 });
            }
        }
    }

    // Lines of running text the model's text lacks (not those in its figures, tables and
    // formulas, nor short ones).
    let all_text: Vec<char> = texts.iter().flat_map(|(_, b)| folded(&plain_text(&b.contents))).collect();
    let missing = ndl
        .lines
        .iter()
        .enumerate()
        .filter(|(i, l)| {
            let t = folded(&l.text);
            t.len() >= 6
                && l.kind != LineKind::InFigure
                && !(owner[*i].is_none() && others.iter().any(|b| inside(center(&l.bbox), &b.bbox, margin)))
                && (owner[*i].is_none() || coverage[*i] < 0.6)
                && found_in(&t, &all_text) < 0.6
        })
        .count();

    let mut out = Vec::with_capacity(lines.len() + added.iter().map(|a| a.1.len()).sum::<usize>());
    for (_, new) in added.iter().filter(|a| a.0.is_none()) {
        out.extend(new.iter().cloned());
    }
    for (i, l) in lines.into_iter().enumerate() {
        out.push(l);
        for (_, new) in added.iter().filter(|a| a.0 == Some(i)) {
            out.extend(new.iter().cloned());
        }
    }
    Merged { page: OcrPage { lines: out, regions, ..ndl.clone() }, missing }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(text: &str, bbox: [f32; 4]) -> OcrLine {
        OcrLine { bbox, text: text.into(), vertical: false, kind: LineKind::Main, conf: 0.9, block: Some(0), turn: 0 }
    }

    fn page(lines: Vec<OcrLine>) -> OcrPage {
        OcrPage { width: 1000, height: 1000, lines, regions: Vec::new(), vertical: false, turn: 0 }
    }

    fn block(class: &str, bbox: [f32; 4], contents: &str) -> Block {
        Block { class: class.into(), bbox, contents: contents.into() }
    }

    #[test]
    fn parses_and_salvages_output() {
        let raw = r#"{"page":[{"class":"text","bbox":[100,200,300,400],"contents":"b","order":2},{"class":"title","bbox":[0,0,1000,100],"contents":"a","order":1}]}"#;
        let b = parse(raw, 2000.0, 1000.0);
        assert_eq!(b.iter().map(|b| b.contents.as_str()).collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!(b[1].bbox, [200.0, 200.0, 600.0, 400.0]);
        // Cut off in the third block: the two before it are kept.
        let cut = r#"{"page":[{"class":"text","bbox":[0,0,10,10],"contents":"x {\"}","order":1},{"class":"text","bbox":[0,0,10,10],"contents":"y","order":2},{"class":"text","bbox":[0,0,10,10],"contents":"zzz"#;
        assert_eq!(parse(cut, 1000.0, 1000.0).iter().map(|b| b.contents.as_str()).collect::<Vec<_>>(), ["x {\"}", "y"]);
    }

    #[test]
    fn inline_formulas_become_characters() {
        assert_eq!(plain_text(r"\(\mathrm{SiO}_{2}\) と \(10^{-3}\) Pa"), "SiO₂ と 10⁻³ Pa");
        assert_eq!(plain_text(r"\(\alpha = 0.5\,\mathrm{mm}\)"), "α = 0.5mm");
        assert_eq!(plain_text(r"\(\frac{a}{b}\)"), "a/b");
        assert_eq!(plain_text(r"\(x_{ij}\)"), "xij");
        assert_eq!(plain_text("no math"), "no math");
        assert_eq!(plain_text(r"である．\(\Box\)"), "である．□");
    }

    #[test]
    fn block_text_is_cut_at_the_lines() {
        let ndl = page(vec![
            line("地層の境界は明障で", [100.0, 100.0, 500.0, 120.0]),
            line("あり,不整合と考えら", [100.0, 125.0, 500.0, 145.0]),
            line("れる。", [100.0, 150.0, 200.0, 170.0]),
        ]);
        let m = merge(&ndl, &[block("text", [90.0, 95.0, 510.0, 175.0], "地層の境界は明瞭であり、不整合と考えられる。")]);
        let t: Vec<&str> = m.page.lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(t, ["地層の境界は明瞭で", "あり、不整合と考えら", "れる。"]);
        assert_eq!(m.missing, 0);
    }

    #[test]
    fn a_line_the_model_left_out_keeps_its_text_and_is_counted() {
        let ndl = page(vec![
            line("The first line of text", [100.0, 100.0, 500.0, 120.0]),
            line("and the second line here", [100.0, 125.0, 500.0, 145.0]),
            line("then a third one ends it.", [100.0, 150.0, 500.0, 170.0]),
        ]);
        let m = merge(&ndl, &[block("text", [90.0, 95.0, 510.0, 175.0], "The first line of text and the second line here")]);
        assert_eq!(m.page.lines[2].text, "then a third one ends it.");
        assert_eq!(m.missing, 1);
    }

    #[test]
    fn text_of_other_lines_does_not_pile_onto_the_last() {
        let ndl = page(vec![line("The first line of text", [100.0, 100.0, 500.0, 120.0]), line("and the second line.", [100.0, 125.0, 500.0, 145.0])]);
        let m = merge(
            &ndl,
            &[block("text", [90.0, 95.0, 510.0, 150.0], "The first line of text and the second line. Then the model went on with text NDLOCR has elsewhere.")],
        );
        assert_eq!(m.page.lines[1].text, "and the second line.");
        // A stray full stop NDLOCR missed goes with the line before it.
        let ndl = page(vec![line("地層の境界は明瞭であり", [100.0, 100.0, 500.0, 120.0]), line("不整合と考えられる", [100.0, 125.0, 500.0, 145.0])]);
        let m = merge(&ndl, &[block("text", [90.0, 95.0, 510.0, 150.0], "地層の境界は明瞭であり、不整合と考えられる。")]);
        assert_eq!(m.page.lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(), ["地層の境界は明瞭であり、", "不整合と考えられる。"]);
    }

    #[test]
    fn a_line_reaching_into_the_next_block_keeps_its_start() {
        // NDLOCR reads the end of a heading and the start of the paragraph as one line.
        let ndl = page(vec![
            line("3.3.反応速度と亀裂パタ-", [100.0, 100.0, 900.0, 120.0]),
            line("ンの変化本研究では,マトリッ", [100.0, 130.0, 900.0, 150.0]),
            line("クスの反応を調べた.", [100.0, 155.0, 500.0, 175.0]),
        ]);
        let m = merge(
            &ndl,
            &[block("title", [95.0, 95.0, 905.0, 124.0], "3.3. 反応速度と亀裂パターンの変化"), block("text", [95.0, 132.0, 905.0, 180.0], "本研究では、マトリックスの反応を調べた。")],
        );
        let t: Vec<&str> = m.page.lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(t, ["3.3. 反応速度と亀裂パター", "ンの変化本研究では、マトリッ", "クスの反応を調べた。"]);
        // The model leaving out a reference number.
        let ndl = page(vec![line("[28] I. C. Wright, J. A. Gamble, \"Southern", [100.0, 100.0, 900.0, 120.0])]);
        let m = merge(&ndl, &[block("text", [95.0, 95.0, 905.0, 124.0], "I. C. Wright, J. A. Gamble, “Southern")]);
        assert_eq!(m.page.lines[0].text, "[28] I. C. Wright, J. A. Gamble, “Southern");
    }

    #[test]
    fn a_block_over_part_of_a_line_adds_no_line() {
        let ndl = page(vec![line("[30] P. D. Nunn, \"On the convergence", [100.0, 100.0, 900.0, 120.0])]);
        let m = merge(&ndl, &[block("text", [98.0, 98.0, 140.0, 122.0], "[30]"), block("text", [150.0, 95.0, 905.0, 124.0], "P. D. Nunn, “On the convergence")]);
        assert_eq!(m.page.lines.len(), 1);
        assert_eq!(m.page.lines[0].text, "[30] P. D. Nunn, “On the convergence");
        // The number's box loose around it, the line starting inside it.
        let ndl = page(vec![line("271 R. S. Fiske, J. Naka", [144.0, 158.0, 644.0, 172.0])]);
        let m = merge(&ndl, &[block("text", [133.0, 153.0, 162.0, 178.0], "[27]"), block("text", [193.0, 153.0, 645.0, 180.0], "R. S. Fiske, J. Naka")]);
        assert_eq!(m.page.lines.len(), 1);
    }

    #[test]
    fn hyphens_at_line_ends_stay() {
        let ndl = page(vec![line("using the numeri-", [100.0, 100.0, 500.0, 120.0]), line("cal model of rock", [100.0, 125.0, 500.0, 145.0])]);
        let m = merge(&ndl, &[block("text", [90.0, 95.0, 510.0, 150.0], "using the numerical model of rock")]);
        assert_eq!(m.page.lines[0].text, "using the numeri-");
        assert_eq!(m.page.lines[1].text, "cal model of rock");
    }

    #[test]
    fn figures_keep_the_ndl_reading_and_new_text_gets_lines() {
        let mut fig = line("Fig label", [600.0, 600.0, 700.0, 620.0]);
        fig.kind = LineKind::InFigure;
        let ndl = page(vec![line("本文の一行目です", [100.0, 100.0, 500.0, 120.0]), fig]);
        let m = merge(
            &ndl,
            &[
                block("text", [90.0, 95.0, 510.0, 125.0], "本文の一行目です"),
                block("figure", [550.0, 550.0, 900.0, 900.0], ""),
                block("caption", [100.0, 300.0, 500.0, 345.0], "図1 NDLOCR が見落とした説明文の一行目と二行目"),
            ],
        );
        assert!(m.page.lines.iter().any(|l| l.text == "Fig label" && l.kind == LineKind::InFigure));
        assert_eq!(m.missing, 0);
        let caps: Vec<&OcrLine> = m.page.lines.iter().filter(|l| l.kind == LineKind::Caption).collect();
        assert_eq!(caps.len(), 2, "{:?}", m.page.lines);
        assert_eq!(caps.iter().map(|l| l.text.as_str()).collect::<String>().replace(' ', ""), "図1NDLOCRが見落とした説明文の一行目と二行目");
    }
}
