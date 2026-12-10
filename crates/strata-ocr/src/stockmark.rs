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
pub const ENGINE: &str = "Stockmark-OCR Q8_0 + NDLOCR-Lite 2.0.0 r2";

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
    /// Per character of `contents`, how sure the model was of it: the margin of the logit
    /// of the token it came from over the runner-up's (the smallest, for a character from
    /// several tokens). Empty when not known.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub margin: Vec<f32>,
    /// Per character of `contents`, the runner-up's character where one token gave just
    /// this character and the runner-up was one character too; '\0' otherwise. Empty when
    /// not known.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub alt: String,
}

/// How sure the model was of its output: per byte, the token it came from; per token, the
/// margin of its logit over the runner-up's, and the runner-up's text.
#[derive(Clone, Debug, Default)]
pub struct Scores {
    pub byte_token: Vec<u32>,
    pub margin: Vec<f32>,
    pub alt: Vec<String>,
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
    parse_scored(raw, None, width, height)
}

/// [`parse`], with the model's confidence in each byte of `raw` put on the characters of
/// the blocks.
pub fn parse_scored(raw: &str, scores: Option<&Scores>, width: f32, height: f32) -> Vec<Block> {
    let objects: Vec<serde_json::Value> = match serde_json::from_str::<serde_json::Value>(raw) {
        Ok(v) => v.get("page").and_then(|p| p.as_array()).cloned().unwrap_or_default(),
        Err(_) => salvage(raw),
    };
    let mut blocks: Vec<(f64, usize, Block)> = Vec::new();
    // Where in `raw` the search for the next block's text starts (the objects come in the
    // order of the output).
    let mut cursor = 0;
    for (i, o) in objects.iter().enumerate() {
        let Some(b) = o.get("bbox").and_then(|b| b.as_array()).filter(|b| b.len() == 4) else { continue };
        let n: Vec<f32> = b.iter().map(|v| v.as_f64().unwrap_or(0.0) as f32).collect();
        let bbox = [n[0] * width / 1000.0, n[1] * height / 1000.0, n[2] * width / 1000.0, n[3] * height / 1000.0];
        let class = o.get("class").and_then(|c| c.as_str()).unwrap_or("text").to_string();
        let contents = o.get("contents").and_then(|c| c.as_str()).unwrap_or("").to_string();
        let order = o.get("order").and_then(|v| v.as_f64()).unwrap_or(i as f64);
        let (margin, alt) = scores.map(|sc| char_scores(raw, &contents, sc, &mut cursor)).unwrap_or_default();
        blocks.push((order, i, Block { class, bbox, contents, margin, alt }));
    }
    blocks.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    blocks.into_iter().map(|(_, _, b)| b).collect()
}

/// The model's confidence in each character of a block's text (see [`Block::margin`] and
/// [`Block::alt`]), found by the text's JSON form in the output from `cursor` on. Nothing
/// when the output wrote the text otherwise (escapes serde_json does not use).
fn char_scores(raw: &str, contents: &str, sc: &Scores, cursor: &mut usize) -> (Vec<f32>, String) {
    let Ok(enc) = serde_json::to_string(contents) else { return Default::default() };
    let Some(at) = raw.get(*cursor..).and_then(|r| r.find(&enc)) else { return Default::default() };
    let start = *cursor + at;
    *cursor = start + enc.len();
    if sc.byte_token.len() < *cursor {
        return Default::default();
    }
    let mut margin = Vec::with_capacity(contents.len());
    let mut alt = String::with_capacity(contents.len());
    let mut q = start + 1;
    let mut buf = [0u8; 4];
    for c in contents.chars() {
        let len = serde_json::to_string(c.encode_utf8(&mut buf) as &str).map_or(c.len_utf8(), |e| e.len() - 2);
        let toks = &sc.byte_token[q..q + len];
        let m = toks.iter().map(|&t| sc.margin[t as usize]).fold(f32::INFINITY, f32::min);
        let t = toks[0];
        // One token gave just this character: its runner-up stands for the character.
        let alone = toks.iter().all(|&x| x == t) && (q == 0 || sc.byte_token[q - 1] != t) && sc.byte_token.get(q + len) != Some(&t);
        let mut ra = sc.alt[t as usize].chars();
        let a = match (alone, ra.next(), ra.next()) {
            (true, Some(a), None) => a,
            _ => '\0',
        };
        margin.push(m);
        alt.push(a);
        q += len;
    }
    (margin, alt)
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
    // (A soft hyphen the model sometimes writes before a hyphen at a line's end, and two
    // apostrophes for a double prime: 34.3''.)
    out.retain(|c| c != '\u{AD}');
    if out.contains("''") {
        out = out.replace("''", "\"");
    }
    if out.contains('^') || out.contains("_{") {
        out = tex_scripts(&out);
    }
    // (Letters for apostrophes, Hawaiʻi; the page has quotes.)
    out = out.replace('ʻ', "‘").replace('ʼ', "’");
    // (Full-width Latin letters, digits and signs, "ＮＡＴＯ（表１）", as NDLOCR writes them:
    // the standard reading's text and searches find them. Not the wave dash, "120年～250年".)
    if out.chars().any(|c| matches!(c, '\u{FF01}'..='\u{FF5D}' | '\u{3000}')) {
        out = out
            .chars()
            .map(|c| match c {
                '\u{FF01}'..='\u{FF5D}' => char::from_u32(c as u32 - 0xFEE0).unwrap_or(c),
                '\u{3000}' => ' ',
                _ => c,
            })
            .collect();
    }
    // (Spaces next to kanji or kana: a heading or a name set with its characters spaced out,
    // "謝　辞", or the space the type leaves around Latin letters and digits in Japanese,
    // "MIV が P 層", which NDLOCR reads without.)
    if out.chars().any(char::is_whitespace) {
        let c: Vec<char> = out.chars().collect();
        let mut kept = String::with_capacity(out.len());
        let mut i = 0;
        while i < c.len() {
            if c[i].is_whitespace() {
                let e = i + c[i..].iter().take_while(|x| x.is_whitespace() && **x != '\n').count();
                if e > i && i > 0 && e < c.len() && (japanese(c[i - 1]) || japanese(c[e])) {
                    i = e;
                    continue;
                }
            }
            kept.push(c[i]);
            i += 1;
        }
        out = kept;
    }
    // (Brackets the model puts around a superscript letter, "Haughton⁽ᵃ⁾", for the letter
    // the page has.)
    if out.contains('⁽') {
        let c: Vec<char> = out.chars().collect();
        let script_letter = |x: Option<&char>| x.is_some_and(|&x| matches!(x as u32, 0x1D2C..=0x1D6A | 0x2071 | 0x207F | 0x02B0..=0x02B8));
        out = c
            .iter()
            .enumerate()
            .filter(|&(i, &x)| !(x == '⁽' && script_letter(c.get(i + 1)) || x == '⁾' && script_letter(i.checked_sub(1).and_then(|k| c.get(k)))))
            .map(|(_, &x)| x)
            .collect();
    }
    out
}

/// Superscripts and subscripts the model wrote outside a formula ("なかった^{8}.",
/// "km^3/yr", "^40Ar") as characters. (A subscript only in braces: "file_1" is a name.)
fn tex_scripts(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find(['^', '_']) {
        let sup = rest[i..].starts_with('^');
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let digits = after.chars().take_while(|c| c.is_ascii_digit() || matches!(c, '+' | '-')).count();
        match (after.strip_prefix('{'), after.find('}')) {
            (Some(_), Some(j)) if j <= 12 => {
                let g = &after[1..j];
                let scripted: Option<String> = g.chars().map(|x| script_char(x, sup)).collect();
                out.push_str(&scripted.unwrap_or_else(|| g.to_string()));
                rest = &after[j + 1..];
            }
            _ if sup && digits > 0 && digits <= 4 => {
                out.extend(after[..digits].chars().filter_map(|x| script_char(x, true)));
                rest = &after[digits..];
            }
            _ => {
                out.push_str(&rest[i..i + 1]);
                rest = after;
            }
        }
    }
    out.push_str(rest);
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
        "Leftarrow" => "⇐",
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
        "Leftrightarrow" | "iff" => "⇔",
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
/// The combining mark of an accent command (\dot{x} → ẋ).
fn tex_accent(name: &str) -> Option<char> {
    Some(match name {
        "dot" => '\u{307}',
        "ddot" => '\u{308}',
        "hat" | "widehat" => '\u{302}',
        "bar" => '\u{304}',
        "overline" => '\u{305}',
        "tilde" | "widetilde" => '\u{303}',
        "vec" => '\u{20D7}',
        "acute" => '\u{301}',
        "grave" => '\u{300}',
        "breve" => '\u{306}',
        "check" => '\u{30C}',
        _ => return None,
    })
}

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
                    // A backslash and one other character: spacing, a line break (\\), or an
                    // escaped character.
                    match c.get(i + 1) {
                        Some('\\') => out.push(' '),
                        Some(&x) if !matches!(x, ',' | ';' | ':' | '!' | ' ') => out.push(x),
                        _ => {}
                    }
                    i += 2;
                    continue;
                }
                let name: String = c[i + 1..k].iter().collect();
                if let Some(sym) = tex_symbol(&name) {
                    out.push_str(sym);
                } else if name == "frac" || name == "dfrac" || name == "tfrac" {
                    let (a, j) = group(&c, k);
                    let (b, j) = group(&c, j);
                    out.push_str(&format!("{a}/{b}"));
                    i = j;
                    continue;
                } else if let Some(mark) = tex_accent(&name) {
                    let (a, j) = group(&c, k);
                    out.push_str(&a);
                    out.push(mark);
                    i = j;
                    continue;
                } else if name == "textsuperscript" || name == "textsubscript" {
                    let (a, j) = group(&c, k);
                    let scripted: Option<String> = a.chars().map(|x| script_char(x, name == "textsuperscript")).collect();
                    out.push_str(&scripted.unwrap_or(a));
                    i = j;
                    continue;
                } else if name == "tag" {
                    // An equation number.
                    let (a, j) = group(&c, k);
                    out.push_str(&format!("({a})"));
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
            // (An alignment tab of a display formula.)
            '{' | '}' | '&' => i += 1,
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
    if n.saturating_mul(m) > 32_000_000 {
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

/// The stretch of `text` closest to `line` (least edit distance): the share of `line`
/// found there (1 = all of it), and the stretch's first and last characters.
fn locate(line: &[char], text: &[char]) -> Option<(f32, usize, usize)> {
    if line.is_empty() || text.is_empty() || line.len().saturating_mul(text.len()) > 20_000_000 {
        return None;
    }
    let m = text.len();
    // (cost, where in `text` the stretch starts)
    let mut prev: Vec<(u32, u32)> = (0..=m).map(|j| (0, j as u32)).collect();
    let mut cur = vec![(0u32, 0u32); m + 1];
    for (i, &lc) in line.iter().enumerate() {
        cur[0] = (i as u32 + 1, 0);
        for j in 0..m {
            let diag = (prev[j].0 + u32::from(lc != text[j]), prev[j].1);
            let up = (prev[j + 1].0 + 1, prev[j + 1].1);
            let left = (cur[j].0 + 1, cur[j].1);
            cur[j + 1] = if diag.0 <= up.0 && diag.0 <= left.0 { diag } else if up.0 <= left.0 { up } else { left };
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    let (end, &(d, start)) = prev.iter().enumerate().min_by_key(|(_, x)| x.0)?;
    (end > start as usize).then(|| (1.0 - d as f32 / line.len() as f32, start as usize, end - 1))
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

/// Where the model's letter or digit differs from NDLOCR's and the margin of its logit over
/// the runner-up's is below this, NDLOCR's stands; and so for a kanji or kana, below
/// [`DOUBT_CJK`]. (In tests NDLOCR was right more often than the model below these
/// margins, and the model above them: on kanji and kana below a margin of 3, NDLOCR 64
/// times and the model 7. Where one is a sign or a character of another kind, the model
/// was right far more often at any margin.)
const DOUBT: f32 = 2.0;
const DOUBT_CJK: f32 = 4.0;

/// Whether NDLOCR's character `n` stands for the model's `m`, read with `sure` (the
/// model's margin and runner-up).
fn keep_ndl(n: char, m: char, sure: (f32, char)) -> bool {
    // (The model writes old forms of kanji, 變 for 変, that the page does not have: NDLOCR
    // read the new one.)
    if shinjitai(m) == Some(n) {
        true
    } else if n.is_ascii_alphanumeric() && m.is_ascii_alphanumeric() {
        sure.0 < DOUBT
    } else if is_cjk(n) && is_cjk(m) {
        sure.0 < DOUBT_CJK
    } else {
        false
    }
}

/// Old forms of kanji (kyūjitai) and the forms Japanese is now written in, in pairs.
const OLD_NEW: &str = "乘乗亂乱亞亜佛仏來来傳伝價価兒児兩両凜凛剩剰劍剣劑剤勞労勳勲勵励區区卽即參参單単嚴厳圈圏國国圍囲圓円圖図團団增増墮堕壓圧壘塁壞壊壽寿奬奨姊姉孃嬢學学寢寝實実寫写寶宝將将專専對対屆届屬属峽峡巢巣帶帯廢廃廣広廳庁彈弾徑径從従徵徴德徳恆恒惡悪惱悩愼慎應応懷懐戀恋戰戦拂払拔抜拜拝挾挟插挿搖揺搜捜擇択擊撃擔担擧挙擴拡攝摂收収效効敍叙敕勅數数斷断晉晋晝昼曆暦曾曽會会條条榮栄樂楽樓楼樞枢樣様檢検櫻桜權権步歩歲歳歷歴殘残每毎氣気沒没淚涙淨浄淺浅溫温滯滞滿満潛潜澁渋澤沢濕湿濟済濱浜瀧滝瀨瀬灣湾燈灯燒焼營営爐炉爭争狀状狹狭獨独獵猟獸獣獻献瓣弁甁瓶當当疊畳癡痴發発盜盗盡尽眞真硏研碎砕礦鉱祕秘禪禅禮礼稱称稻稲穗穂竊窃竝並粹粋絲糸經経綠緑縣県縱縦總総繩縄繼継續続纖繊缺欠聯連聲声聽聴肅粛腦脳膽胆臟臓臺台與与舊旧舖舗莊荘莖茎萬万薰薫藏蔵藝芸藥薬處処號号螢蛍蟲虫蠻蛮衞衛覽覧觀観觸触謠謡證証譯訳譽誉讀読變変讓譲豐豊豫予貳弐賣売賴頼踐践輕軽轉転辨弁辭辞辯弁遞逓遲遅邊辺郞郎醉酔釋釈錄録錢銭鎭鎮鐵鉄鑄鋳鑛鉱關関隨随險険隱隠隸隷雙双雜雑霸覇靈霊靜静顯顕飜翻餘余騷騒驗験驛駅髓髄體体髮髪鬭闘鷄鶏鹽塩麥麦黃黄黑黒默黙點点黨党齊斉齒歯齡齢龍竜";

/// The form a kanji is now written in, for an old form.
fn shinjitai(c: char) -> Option<char> {
    static MAP: std::sync::OnceLock<std::collections::HashMap<char, char>> = std::sync::OnceLock::new();
    let map = MAP.get_or_init(|| {
        let v: Vec<char> = OLD_NEW.chars().collect();
        v.chunks(2).map(|p| (p[0], p[1])).collect()
    });
    map.get(&c).copied()
}

/// Whether NDLOCR's character `n` is a Japanese bracket the model wrote as a square one
/// (「 〔 as [), and NDLOCR's line has the other of the pair. (Not 〈 for <: NDLOCR reads ＜
/// as 〈.)
fn japanese_bracket(n: char, m: char, line: &str) -> bool {
    let m = fold(m);
    const PAIRS: [(char, char); 5] = [('「', '」'), ('『', '』'), ('〔', '〕'), ('【', '】'), ('〖', '〗')];
    let latin = |c: char| match c {
        '「' | '『' | '〔' | '【' | '〖' => '[',
        '」' | '』' | '〕' | '】' | '〗' => ']',
        _ => '\0',
    };
    latin(n) == m && PAIRS.iter().any(|&(o, c)| (n == o && line.contains(c)) || (n == c && line.contains(o)))
}

/// A leader of dots (in a contents page or an index), which the model shortens.
fn leader(s: &[char]) -> bool {
    s.iter().all(|&c| matches!(c, '.' | '．' | '…' | '‥'))
}

/// Whether characters are mostly a few repeated over and over ("ababa": two and a half
/// times or more, at least half of them).
fn repeats(s: &[char]) -> bool {
    (1..=4).any(|p| {
        let (mut run, mut best) = (0, 0);
        for k in p..s.len() {
            run = if s[k] == s[k - p] { run + 1 } else { 0 };
            best = best.max(run);
        }
        best + p > 2 * p && (best + p) * 2 >= s.len()
    })
}

/// Runs of this many or more of NDLOCR's characters in a line that nothing in the model's
/// text lines up with, between characters that do, are kept (a stretch the model left out).
const GAP: usize = 8;
/// A shorter run is kept where the model was unsure of what it wrote after it (its margin
/// below this): it skipped a letter or a word ("magma|tic" for "magmastatic"). Not digits
/// alone, which NDLOCR adds as often as the model leaves them out.
const SKIPPED: f32 = 4.0;

/// Per character of a block's plain text (see [`plain_text`]): the model's margin and
/// runner-up ([`Block::margin`], [`Block::alt`]). Characters a formula became, and all of
/// them when the model's confidence is not known, count as sure.
fn plain_scores(b: &Block, text: &str) -> Vec<(f32, char)> {
    let n = text.chars().count();
    let sure = vec![(f32::INFINITY, '\0'); n];
    let alt: Vec<char> = b.alt.chars().collect();
    let a: Vec<char> = b.contents.chars().collect();
    if b.margin.len() != a.len() || alt.len() != a.len() {
        return sure;
    }
    if text == b.contents {
        return b.margin.iter().copied().zip(alt).collect();
    }
    let t: Vec<char> = text.chars().collect();
    let Some(map) = align(&a, &t, &vec![false; a.len() + 1]) else { return sure };
    map.iter()
        .enumerate()
        .map(|(j, m)| match *m {
            Some(i) if fold(a[i]) == fold(t[j]) => (b.margin[i], alt[i]),
            _ => (f32::INFINITY, '\0'),
        })
        .collect()
}

/// The cells of a table in the model's HTML, row by row, as plain text.
fn table_cells(html: &str) -> Vec<Vec<String>> {
    let unescape = |s: &str| plain_text(s.replace("&amp;", "&").replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&nbsp;", " ").trim());
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut cell: Option<String> = None;
    let mut rest = html;
    while let Some(i) = rest.find('<') {
        if let Some(c) = cell.as_mut() {
            c.push_str(&rest[..i]);
        }
        let Some(j) = rest[i..].find('>') else { break };
        let tag = rest[i + 1..i + j].trim().to_ascii_lowercase();
        let name = tag.split_whitespace().next().unwrap_or("");
        match name {
            "tr" => rows.push(Vec::new()),
            "td" | "th" => cell = Some(String::new()),
            "/td" | "/th" => {
                if let Some(c) = cell.take() {
                    if rows.is_empty() {
                        rows.push(Vec::new());
                    }
                    rows.last_mut().unwrap().push(unescape(&c));
                }
            }
            "br" | "br/" => {
                if let Some(c) = cell.as_mut() {
                    c.push(' ');
                }
            }
            _ => {}
        }
        rest = &rest[i + j + 1..];
    }
    rows
}

/// The cell, or run of up to three cells of a row, closest to a line of a table, if it is
/// close (an edit for every four characters at most) and closer than any other.
fn closest_cell(line: &str, rows: &[Vec<String>]) -> Option<String> {
    let l = folded(line);
    if l.is_empty() {
        return None;
    }
    let mut best: Option<(usize, String)> = None;
    let mut tie = false;
    for row in rows {
        for i in 0..row.len() {
            for n in 1..=3.min(row.len() - i) {
                let text = row[i..i + n].join(" ");
                let d = distance(&l, &folded(&text));
                match &best {
                    Some((bd, bt)) if d > *bd || (d == *bd && folded(bt) == folded(&text)) => {}
                    Some((bd, _)) if d == *bd => tie = true,
                    _ => {
                        best = Some((d, text));
                        tie = false;
                    }
                }
            }
        }
    }
    let (d, text) = best?;
    (d > 0 && !tie && d * 4 <= l.len().max(4)).then_some(text)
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
fn split(lines: &[&str], text: &str, scores: &[(f32, char)]) -> Vec<(Option<String>, f32)> {
    // Characters of the lines (spaces left out): folded, as read, the line, the byte range in it.
    let mut a: Vec<char> = Vec::new();
    let mut orig_a: Vec<char> = Vec::new();
    let mut owner_a: Vec<usize> = Vec::new();
    let mut at_a: Vec<(usize, usize)> = Vec::new();
    for (k, l) in lines.iter().enumerate() {
        for (i, c) in l.char_indices().filter(|(_, c)| !c.is_whitespace()) {
            a.push(fold(c));
            orig_a.push(c);
            owner_a.push(k);
            at_a.push((i, i + c.len_utf8()));
        }
    }
    // Characters of the block's text (spaces left out), each with its byte range and how
    // sure the model was of it.
    let spans: Vec<(usize, usize)> = text.char_indices().filter(|(_, c)| !c.is_whitespace()).map(|(i, c)| (i, i + c.len_utf8())).collect();
    let b: Vec<char> = text.chars().filter(|c| !c.is_whitespace()).map(fold).collect();
    let orig_b: Vec<char> = text.chars().filter(|c| !c.is_whitespace()).collect();
    let sure: Vec<(f32, char)> = if scores.len() == text.chars().count() {
        text.chars().zip(scores).filter(|(c, _)| !c.is_whitespace()).map(|(_, s)| *s).collect()
    } else {
        vec![(f32::INFINITY, '\0'); b.len()]
    };
    let mut out = vec![(None, 0.0f32); lines.len()];
    if b.is_empty() || a.is_empty() {
        return out;
    }
    let len_a = |k: usize| owner_a.iter().filter(|&&o| o == k).count();
    let breaks: Vec<bool> = (0..=a.len()).map(|i| i == 0 || i == a.len() || owner_a[i - 1] != owner_a[i]).collect();
    let Some(map) = align(&a, &b, &breaks) else {
        // Too long to align (a block of some 5,000 characters): NDLOCR's lines as they are.
        // (Shared out by length, the text would drift off the lines' ends.)
        for o in &mut out {
            o.1 = 1.0;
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
        // Between two lines, characters that close the line before (a full stop, a unit
        // after a number) go with it, the rest with the line after.
        let mut with_prev = prev.is_some() && from > 0;
        let mut unit = from > 0 && orig_b[from - 1].is_ascii_digit();
        for (j, &c) in orig_b.iter().enumerate().take(to).skip(from) {
            with_prev &= closes(c) || (unit && (matches!(c, '°' | '℃' | '%' | '‰' | '′' | '″') || c.is_alphabetic() && !is_cjk(c)));
            unit = unit || matches!(c, '°' | '℃');
            let k = match (prev, next) {
                (Some(p), Some(n)) => if with_prev { p } else { n },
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
        // The model's characters, but NDLOCR's where they differ and the model was unsure;
        // each with NDLOCR's character it lines up with.
        let mut chars: Vec<(char, Option<char>)> = Vec::with_capacity(e + 1 - s);
        let mut j = s;
        let mut last_i: Option<usize> = None;
        for c in text[spans[s].0..spans[e].1].chars() {
            if c.is_whitespace() {
                // (A line break in the model's text: the lines are NDLOCR's.)
                chars.push((' ', None));
                continue;
            }
            // A stretch of the line the model left out (a run of NDLOCR's characters that
            // nothing lines up with, between two that do): NDLOCR's. Not a run of a few
            // characters repeated, which NDLOCR made up ("研造研造研造").
            if let Some(i) = map[j].filter(|&i| owner_a[i] == k) {
                if let Some(p) = last_i
                    && i - p > 1
                {
                    let run = &a[p + 1..i];
                    let keep = if i - p > GAP { !repeats(run) || leader(run) } else { leader(run) || (sure[j].0 < SKIPPED && !run.iter().all(char::is_ascii_digit)) };
                    if keep {
                        chars.extend(lines[k][at_a[p].1..at_a[i].0].chars().map(|x| (x, Some(x))));
                    }
                }
                last_i = Some(i);
            }
            let c = match map[j] {
                Some(i) if a[i] != b[j] && (keep_ndl(orig_a[i], c, sure[j]) || japanese_bracket(orig_a[i], c, lines[k])) => orig_a[i],
                _ => c,
            };
            chars.push((c, map[j].map(|i| orig_a[i])));
            j += 1;
        }
        let mut part = recase(&chars);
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

/// A block's lines in the order they read: NDLOCR's, but vertical ones from right to left
/// (NDLOCR has them from the top on a page that also has horizontal text, a table).
fn in_order(mut members: Vec<usize>, lines: &[OcrLine]) -> Vec<usize> {
    if members.iter().all(|&i| lines[i].vertical) {
        members.sort_by(|&a, &b| center(&lines[b].bbox).0.total_cmp(&center(&lines[a].bbox).0));
    }
    members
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

/// Whether a character is in JIS X 0208 (as Shift_JIS encodes it): what Japanese is set in.
fn jis(c: char) -> bool {
    let mut buf = [0u8; 4];
    !encoding_rs::SHIFT_JIS.encode(c.encode_utf8(&mut buf)).2
}

/// The model's characters, with the case of a Latin word NDLOCR's where the model's is the
/// less likely: a word NDLOCR read in capitals that the model read as an ordinary word
/// (small capitals, "Yuji USUI", which the model reads in lowercase), or a word whose case
/// the model mixed up ("GropPELLI") and NDLOCR did not. Each character comes with NDLOCR's
/// character it lines up with.
fn recase(chars: &[(char, Option<char>)]) -> String {
    let mut out: Vec<char> = chars.iter().map(|c| c.0).collect();
    let upper = |s: &[char]| s.iter().filter(|c| c.is_ascii_uppercase()).count();
    // (Capitalized or in lowercase.)
    let ordinary = |s: &[char]| s.iter().skip(1).all(|c| c.is_ascii_lowercase());
    // (A lowercase letter and three capitals: "pPEL"; not "KiK", "McCaffrey".)
    let mixed = |s: &[char]| s.windows(4).any(|w| w[0].is_ascii_lowercase() && w[1..].iter().all(char::is_ascii_uppercase));
    let mut i = 0;
    while i < chars.len() {
        if !chars[i].0.is_ascii_alphabetic() {
            i += 1;
            continue;
        }
        let e = i + chars[i..].iter().take_while(|c| c.0.is_ascii_alphabetic()).count();
        let m: Vec<char> = chars[i..e].iter().map(|c| c.0).collect();
        let n: Vec<char> = chars[i..e].iter().filter_map(|c| c.1).filter(char::is_ascii_alphabetic).collect();
        if m.len() >= 3 && n.len() * 3 >= m.len() * 2 && upper(&n) * 3 >= n.len() * 2 && ordinary(&m) {
            for c in &mut out[i..e] {
                *c = c.to_ascii_uppercase();
            }
        } else if mixed(&m) && chars[i..e].iter().all(|c| c.1.is_some_and(|x| fold(x) == fold(c.0))) {
            let n: Vec<char> = chars[i..e].iter().map(|c| c.1.unwrap()).collect();
            if !mixed(&n) {
                out[i..e].copy_from_slice(&n);
            }
        }
        i = e;
    }
    out.into_iter().collect()
}

/// The words of a text in capitals where NDLOCR's line has them in capitals (a word of three
/// letters or more): [`recase`] for text that was not lined up with the line character by
/// character (a table's cell, a line found in another block).
fn capitals_of(ndl: &str, text: &str) -> String {
    let words = |s: &str| -> Vec<String> { s.split(|c: char| !c.is_ascii_alphabetic()).filter(|w| w.len() >= 3).map(str::to_string).collect() };
    let caps: Vec<String> = words(ndl).into_iter().filter(|w| w.chars().all(|c| c.is_ascii_uppercase())).collect();
    if caps.is_empty() {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut word = String::new();
    let flush = |word: &mut String, out: &mut String| {
        let ordinary = word.chars().skip(1).all(|c| c.is_ascii_lowercase());
        if word.len() >= 3 && ordinary && caps.iter().any(|c| c.eq_ignore_ascii_case(word)) {
            out.push_str(&word.to_ascii_uppercase());
        } else {
            out.push_str(word);
        }
        word.clear();
    };
    for c in text.chars() {
        if c.is_ascii_alphabetic() {
            word.push(c);
        } else {
            flush(&mut word, &mut out);
            out.push(c);
        }
    }
    flush(&mut word, &mut out);
    out
}

/// The edit distance of two strings of characters.
fn distance(a: &[char], b: &[char]) -> usize {
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.iter().enumerate() {
        let mut cur = vec![i + 1];
        for (j, y) in b.iter().enumerate() {
            cur.push((prev[j] + usize::from(x != y)).min(prev[j + 1] + 1).min(cur[j] + 1));
        }
        prev = cur;
    }
    prev[b.len()]
}

/// Kanji, kana and the Japanese forms of signs (、 「 ， ．).
fn japanese(c: char) -> bool {
    is_cjk(c) || matches!(c as u32, 0x3001..=0x303F | 0xFF01..=0xFF0F | 0xFF1A..=0xFF20 | 0xFF3B..=0xFF40 | 0xFF5B..=0xFF65)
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
    // Display formulas, whose characters go on NDLOCR's lines too.
    let extra: Vec<(usize, &Block, String)> = blocks
        .iter()
        .enumerate()
        .filter_map(|(i, b)| match b.class.as_str() {
            "formula" => Some((i, b, tex_text(b.contents.trim().trim_start_matches("\\[").trim_end_matches("\\]")))),
            _ => None,
        })
        .filter(|e| !e.2.trim().is_empty())
        .collect();
    // Each line goes to the smallest text block (or formula, table) over its centre.
    let owner: Vec<Option<usize>> = ndl
        .lines
        .iter()
        .map(|l| {
            let c = center(&l.bbox);
            texts.iter().map(|(i, b)| (*i, *b)).chain(extra.iter().map(|e| (e.0, e.1))).filter(|(_, b)| inside(c, &b.bbox, margin)).min_by(|x, y| area(&x.1.bbox).total_cmp(&area(&y.1.bbox))).map(|(i, _)| i)
        })
        .collect();
    let mut sizes: Vec<f32> = ndl.lines.iter().map(|l| if l.vertical { l.bbox[2] - l.bbox[0] } else { l.bbox[3] - l.bbox[1] }).collect();
    sizes.sort_by(f32::total_cmp);
    let type_size = sizes.get(sizes.len() / 2).copied().unwrap_or(0.0);

    // A page in Chinese: the model's characters outside JIS are the page's, not slips.
    let (foreign, cjk) = blocks.iter().flat_map(|b| b.contents.chars()).filter(|&c| is_cjk(c)).fold((0, 0), |(f, n), c| (f + usize::from(!jis(c)), n + 1));
    let chinese = foreign * 20 > cjk;

    // The text of each block, to find a line in when its own block's text does not have it
    // (the model put a block's text in another's box): the text, folded, the byte ranges
    // of its characters.
    type Spans = Vec<(usize, usize)>;
    let page_texts: Vec<(String, Vec<char>, Spans)> = texts
        .iter()
        .map(|(_, b)| {
            let t = plain_text(&b.contents);
            let spans = t.char_indices().filter(|(_, c)| !c.is_whitespace()).map(|(i, c)| (i, i + c.len_utf8())).collect();
            (t.clone(), folded(&t), spans)
        })
        .collect();
    let relocate = |line: &str| -> Option<String> {
        let l = folded(line);
        if l.len() < 4 {
            return None;
        }
        let mut best: Option<(f32, usize, usize, usize)> = None;
        for (k, (_, f, _)) in page_texts.iter().enumerate() {
            if let Some((score, s, e)) = locate(&l, f)
                && best.is_none_or(|b| score > b.0)
            {
                best = Some((score, k, s, e));
            }
        }
        let (score, k, s, e) = best?;
        let (t, _, spans) = &page_texts[k];
        (score >= 0.85).then(|| t[spans[s].0..spans[e].1].to_string())
    };

    let mut lines = ndl.lines.clone();
    let mut coverage = vec![1.0f32; lines.len()];
    let mut regions = ndl.regions.clone();
    // Lines for blocks NDLOCR has no line in, each after the line it follows in reading order.
    let mut added: Vec<(Option<usize>, Vec<OcrLine>)> = Vec::new();
    let mut last_line: Option<usize> = None;
    for (bi, b) in &texts {
        let members = in_order((0..lines.len()).filter(|&i| owner[i] == Some(*bi)).collect(), &ndl.lines);
        let text = plain_text(&b.contents);
        let scores = plain_scores(b, &text);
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
        let parts = split(&ndl_texts, &text, &scores);
        for (k, &i) in members.iter().enumerate() {
            let (part, cov) = &parts[k];
            coverage[i] = *cov;
            let Some(part) = part.as_deref().map(str::trim).filter(|p| !p.is_empty()) else { continue };
            // Little of the line in the block's text: the model left the line out (and its
            // neighbours' characters strayed in), or put it in another block's box. The
            // line as found in the page's text, if it is there; else NDLOCR's.
            let relocated;
            let part = if *cov < 0.5 {
                match relocate(&ndl.lines[i].text) {
                    Some(t) => {
                        relocated = capitals_of(&ndl.lines[i].text, &t);
                        relocated.as_str()
                    }
                    None => continue,
                }
            } else {
                part
            };
            let mut t = part.to_string();
            // A word broken at the end of the line keeps its hyphen, for the reflow to join.
            let next_lower = parts.get(k + 1).and_then(|p| p.0.as_deref()).and_then(|p| p.trim_start().chars().next()).is_some_and(char::is_lowercase);
            if ndl.lines[i].text.trim_end().ends_with('-') && !t.ends_with('-') && next_lower {
                t.push('-');
            }
            // Latin text turned on its side on a page set horizontally (a note in the margin,
            // "Downloaded from ..."): NDLOCR reads it better than the model.
            let l = &ndl.lines[i];
            if !ndl.vertical && l.vertical && l.text.chars().filter(char::is_ascii).count() * 2 > l.text.chars().count() {
                continue;
            }
            // Characters Japanese is not written in (simplified Chinese slipping into the
            // model's reading), where NDLOCR read none: its line, around them it is wrong too.
            let outside_jis = |s: &str| s.chars().any(|c| is_cjk(c) && !jis(c));
            if !chinese && outside_jis(&t) && !outside_jis(&ndl.lines[i].text) {
                continue;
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

    // Lines in a table: each takes the cell (or run of cells in a row) closest to it, if
    // that is close and no other is as close. (The order of the cells and of NDLOCR's lines
    // differ, and a table has many numbers alike.)
    for (ti, b) in blocks.iter().enumerate().filter(|(_, b)| b.class == "table") {
        let cells = table_cells(&b.contents);
        for (i, l) in ndl.lines.iter().enumerate() {
            if owner[i].is_some() || !inside(center(&l.bbox), &b.bbox, margin) || blocks.iter().enumerate().any(|(k, o)| k != ti && o.class == "table" && area(&o.bbox) < area(&b.bbox) && inside(center(&l.bbox), &o.bbox, margin)) {
                continue;
            }
            if let Some(t) = closest_cell(&l.text, &cells) {
                lines[i].text = capitals_of(&l.text, &t);
            }
        }
    }
    for (bi, b, text) in &extra {
        let members = in_order((0..lines.len()).filter(|&i| owner[i] == Some(*bi)).collect(), &ndl.lines);
        if members.is_empty() {
            continue;
        }
        let ndl_texts: Vec<&str> = members.iter().map(|&i| ndl.lines[i].text.as_str()).collect();
        let parts = split(&ndl_texts, text, &plain_scores(b, text));
        for (k, &i) in members.iter().enumerate() {
            let (part, cov) = &parts[k];
            let line_len = folded(&ndl.lines[i].text).len();
            let Some(part) = part.as_deref().map(str::trim).filter(|p| !p.is_empty()) else { continue };
            if *cov < 0.5 && folded(part).len() * 2 < line_len {
                continue;
            }
            lines[i].text = part.to_string();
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
        Block { class: class.into(), bbox, contents: contents.into(), margin: Vec::new(), alt: String::new() }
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
        assert_eq!(plain_text(r"\(\mathrm{SiO}_{2}\) と \(10^{-3}\) Pa"), "SiO₂と10⁻³ Pa");
        assert_eq!(plain_text(r"\(\alpha = 0.5\,\mathrm{mm}\)"), "α = 0.5mm");
        assert_eq!(plain_text(r"\(\frac{a}{b}\)"), "a/b");
        assert_eq!(plain_text(r"\(x_{ij}\)"), "xij");
        assert_eq!(plain_text("no math"), "no math");
        assert_eq!(plain_text(r"である．\(\Box\)"), "である.□");
        assert_eq!(tex_text(r"V'=V_1\cup V_2\tag{3}"), "V'=V₁∪ V₂(3)");
        assert_eq!(plain_text(r"initial \(\textsuperscript{87}\)Sr"), "initial ⁸⁷Sr");
        assert_eq!(tex_text(r"\dot{\varepsilon}_4"), "ε\u{307}₄");
        assert_eq!(tex_text(r"a &= b \\ c &= d"), "a = b   c = d");
        assert_eq!(plain_text("Erup\u{AD}-"), "Erup-");
        assert_eq!(plain_text("31°37'57.7''N"), "31°37'57.7\"N");
        assert_eq!(plain_text("なかった^{8}). a_b"), "なかった⁸). a_b");
        assert_eq!(plain_text("2 km^3/yr, ^40Ar-^39Ar, file_1, x^y"), "2 km³/yr, ⁴⁰Ar-³⁹Ar, file_1, x^y");
        assert_eq!(plain_text("Haughton⁽ᵃ⁾, Hawaiʻi"), "Haughtonᵃ, Hawai‘i");
        assert_eq!(plain_text("VI．お　わ　り　に 鈴木 建夫 and 日本 Japan\n本\n文"), "VI.おわりに鈴木建夫and日本Japan\n本\n文");
        assert_eq!(plain_text("MIV が P 層 (鮮新世) に，Fig. 6 を"), "MIVがP層(鮮新世)に,Fig. 6を");
        assert_eq!(plain_text("ＮＡＴＯ（表１）　西暦１２０年～２５０年"), "NATO(表1)西暦120年～250年");
        assert!(keep_ndl('変', '變', (9.0, '\0')));
    }

    #[test]
    fn small_capitals_keep_ndlocr_s_case() {
        let pair = |m: &str, n: &str| -> Vec<(char, Option<char>)> { m.chars().zip(n.chars()).map(|(a, b)| (a, (b != '_').then_some(b))).collect() };
        assert_eq!(recase(&pair("Yuji Usui*", "Yuji UsU1*")), "Yuji USUI*");
        assert_eq!(recase(&pair("Takeshi Saito", "Takeshi SAITO")), "Takeshi SAITO");
        assert_eq!(recase(&pair("GropPELLI G", "Groppelli G")), "Groppelli G");
        // An ordinary word stays the model's, and so does a mixed one NDLOCR read the same.
        assert_eq!(recase(&pair("the MgO", "THE MgO")), "THE MgO");
        assert_eq!(recase(&pair("McCaffrey doi", "McCaffrey Doi")), "McCaffrey doi");
        assert_eq!(recase(&pair("KiK-net mRNA", "KIK-net mRNA")), "KiK-net mRNA");
        assert_eq!(recase(&pair("SiO", "S_O")), "SiO");
        assert_eq!(capitals_of("THORARINSSON (1954) and ROSE et al", "Thorarinsson (1954) and Rose et al."), "THORARINSSON (1954) and ROSE et al.");
        assert_eq!(capitals_of("THE MgO", "the MgO"), "THE MgO");
    }

    #[test]
    fn made_up_repeats_are_found() {
        let r = |s: &str| repeats(&s.chars().collect::<Vec<_>>());
        assert!(r("研造研造研造"));
        assert!(r("究研造研造研造研"));
        assert!(r("造研究研造研造研"));
        assert!(r("・・・・"));
        assert!(!r("機構地震津波海域観測"));
        assert!(!r("abab"));
    }

    #[test]
    fn leaders_and_letters_the_model_skipped_are_ndlocr_s() {
        // An index: the model shortens the leader.
        let p = split(&["石崎融思*………………………242,246"], "石崎融思*……242,246", &[]);
        assert_eq!(p[0].0.as_deref(), Some("石崎融思*………………………242,246"));
        // A rare word the model made a common one: NDLOCR's where the model was unsure.
        let text = "the magmatic limit";
        assert_eq!(split(&["the magmastatic limit"], text, &[]).remove(0).0.as_deref(), Some("the magmatic limit"));
        let unsure = vec![(1.0, '\0'); text.chars().count()];
        assert_eq!(split(&["the magmastatic limit"], text, &unsure).remove(0).0.as_deref(), Some("the magmastatic limit"));
        // Not digits.
        assert_eq!(split(&["in 19998 and"], "in 1998 and", &[(1.0, '\0'); 11]).remove(0).0.as_deref(), Some("in 1998 and"));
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
        assert_eq!(t, ["3.3.反応速度と亀裂パター", "ンの変化本研究では、マトリッ", "クスの反応を調べた。"]);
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
    fn the_model_s_confidence_goes_on_the_characters() {
        let raw = r#"{"page":[{"class":"text","bbox":[0,0,1000,1000],"contents":"地層\"A\"","order":1}]}"#;
        let v = raw.find("地").unwrap();
        let mut byte_token = vec![0u32; v];
        byte_token.extend([1, 1, 1, 2, 2, 2, 3, 3, 3, 3, 3]);
        byte_token.resize(raw.len(), 4);
        let sc = Scores { byte_token, margin: vec![9.0, 0.5, 3.0, 7.0, 9.0], alt: ["", "池", "眉眉", "x", ""].map(String::from).to_vec() };
        let b = parse_scored(raw, Some(&sc), 1000.0, 1000.0);
        assert_eq!(b[0].contents, "地層\"A\"");
        assert_eq!(b[0].margin, [0.5, 3.0, 7.0, 7.0, 7.0]);
        assert_eq!(b[0].alt, "池\0\0\0\0");
        // Output written otherwise than serde_json writes it: no scores.
        let raw = r#"{"page":[{"class":"text","bbox":[0,0,1000,1000],"contents":"\u5730","order":1}]}"#;
        let sc = Scores { byte_token: vec![0; raw.len()], margin: vec![1.0], alt: vec![String::new()] };
        assert!(parse_scored(raw, Some(&sc), 1000.0, 1000.0)[0].margin.is_empty());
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
