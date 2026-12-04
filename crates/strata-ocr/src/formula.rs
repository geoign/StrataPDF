//! Formula recognition (image to LaTeX) with Pix2Text MFR 1.5 (MIT): a DeiT
//! encoder and TrOCR decoder exported to ONNX, decoded greedily.

use std::collections::HashMap;

use image::{RgbImage, imageops};
use ndarray::{Array2, Array4};
use ort::session::Session;
use ort::value::Tensor;
use parking_lot::Mutex;

use crate::models::ModelSet;
use crate::{Device, OcrError};

const SIZE: u32 = 384;
const BOS: i64 = 1;
const EOS: i64 = 2;
const MAX_TOKENS: usize = 400;

pub trait FormulaEngine: Send + Sync {
    fn to_latex(&self, img: &RgbImage) -> Result<String, OcrError>;
}

pub struct Pix2TextMfr {
    encoder: Mutex<Session>,
    decoder: Mutex<Session>,
    /// Token id -> byte-level BPE token.
    vocab: Vec<String>,
    byte_of: HashMap<char, u8>,
}

/// Inverse of GPT-2's `bytes_to_unicode`.
fn byte_decoder() -> HashMap<char, u8> {
    let mut printable: Vec<u32> = (33..=126).chain(161..=172).chain(174..=255).collect();
    let mut chars: Vec<u32> = printable.clone();
    let mut n = 0;
    for b in 0..=255u32 {
        if !printable.contains(&b) {
            printable.push(b);
            chars.push(256 + n);
            n += 1;
        }
    }
    printable.into_iter().zip(chars).map(|(b, c)| (char::from_u32(c).unwrap(), b as u8)).collect()
}

fn load_vocab(path: &std::path::Path) -> Result<Vec<String>, OcrError> {
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path)?).map_err(|e| OcrError::Inference(e.to_string()))?;
    let map = v["model"]["vocab"].as_object().ok_or_else(|| OcrError::Inference("tokenizer vocab missing".into()))?;
    let mut vocab = vec![String::new(); map.len()];
    for (tok, id) in map {
        if let Some(i) = id.as_u64().map(|i| i as usize)
            && i < vocab.len()
        {
            vocab[i] = tok.clone();
        }
    }
    // Added special tokens live outside the BPE vocab.
    if let Some(added) = v["added_tokens"].as_array() {
        for a in added {
            if let (Some(id), Some(c)) = (a["id"].as_u64(), a["content"].as_str())
                && (id as usize) < vocab.len()
            {
                vocab[id as usize] = c.to_string();
            }
        }
    }
    Ok(vocab)
}

impl Pix2TextMfr {
    /// Always runs on the CPU: the decoder's input grows every step, and
    /// DirectML re-plans the graph for each new shape (5-10x slower).
    pub fn load(set: &ModelSet) -> Result<Pix2TextMfr, OcrError> {
        let device = Device::Cpu;
        if !set.is_installed() {
            return Err(OcrError::NotInstalled(set.title.clone()));
        }
        let (encoder, _) = crate::ndl::session(&set.path("encoder_model.onnx"), device)?;
        let (decoder, _) = crate::ndl::session(&set.path("decoder_model.onnx"), device)?;
        Ok(Pix2TextMfr { encoder: Mutex::new(encoder), decoder: Mutex::new(decoder), vocab: load_vocab(&set.path("tokenizer.json"))?, byte_of: byte_decoder() })
    }

    fn decode(&self, ids: &[i64]) -> String {
        let mut bytes = Vec::new();
        for &i in ids {
            let Some(tok) = self.vocab.get(i as usize) else { continue };
            if tok.starts_with('<') && tok.ends_with('>') {
                continue;
            }
            for c in tok.chars() {
                match self.byte_of.get(&c) {
                    Some(b) => bytes.push(*b),
                    None => bytes.extend(c.to_string().as_bytes()),
                }
            }
        }
        String::from_utf8_lossy(&bytes).trim().to_string()
    }

    /// The decoder is stuck in a loop ("\mathrm{~}\mathrm{~}…", "{{}}&{{}}\\…"):
    /// see [`repeated_tail`] and [`loop_block`].
    fn looping(&self, ids: &[i64]) -> bool {
        repeated_tail(ids).is_some_and(|b| loop_block(b, |t| self.decode(t)))
    }
}

/// Whether a block of tokens repeated at the end of the output is a loop. A block that
/// writes a digit is not (a long row of zeros in a matrix), nor is spacing, read from
/// any of its tokens (the block found may start inside "\quad"): the model pads a
/// formula with dozens of "~" or "\quad" to set its number at the margin, and ends it
/// (spacing without end stops at `MAX_TOKENS`).
fn loop_block(block: &[i64], decode: impl Fn(&[i64]) -> String) -> bool {
    (0..block.len()).all(|r| {
        let s = decode(&[&block[r..], &block[..r]].concat());
        !s.contains(|c: char| c.is_ascii_digit()) && (s.contains(['{', '}']) || !blank(&s))
    })
}

const LOOP_BLOCK: usize = 12;
const LOOP_REPEATS: usize = 8;

/// The block of up to `LOOP_BLOCK` tokens that the last tokens repeat `LOOP_REPEATS`
/// times over, if any.
fn repeated_tail(ids: &[i64]) -> Option<&[i64]> {
    (1..=LOOP_BLOCK).find_map(|p| {
        let n = p * LOOP_REPEATS;
        let tail = ids.get(ids.len().checked_sub(n)?..)?;
        let block = &tail[n - p..];
        tail.chunks(p).all(|c| c == block).then_some(block)
    })
}

impl FormulaEngine for Pix2TextMfr {
    fn to_latex(&self, img: &RgbImage) -> Result<String, OcrError> {
        let resized = imageops::resize(img, SIZE, SIZE, imageops::FilterType::CatmullRom);
        let mut arr = Array4::<f32>::zeros((1, 3, SIZE as usize, SIZE as usize));
        for (x, y, p) in resized.enumerate_pixels() {
            for c in 0..3 {
                arr[[0, c, y as usize, x as usize]] = (p[c] as f32 / 255.0 - 0.5) / 0.5;
            }
        }
        let hidden = {
            let mut enc = self.encoder.lock();
            let out = enc.run(ort::inputs!["pixel_values" => Tensor::from_array(arr)?])?;
            out["last_hidden_state"].try_extract_array::<f32>()?.to_owned()
        };
        let mut ids: Vec<i64> = vec![BOS];
        let mut dec = self.decoder.lock();
        let mut finished = false;
        for _ in 0..MAX_TOKENS {
            let input = Array2::<i64>::from_shape_vec((1, ids.len()), ids.clone()).unwrap();
            let out = dec.run(ort::inputs!["input_ids" => Tensor::from_array(input)?, "encoder_hidden_states" => Tensor::from_array(hidden.clone())?])?;
            let logits = out["logits"].try_extract_array::<f32>()?;
            let shape = logits.shape();
            let (steps, vocab) = (shape[1], shape[2]);
            let last: Vec<f32> = logits.iter().skip((steps - 1) * vocab).take(vocab).copied().collect();
            let next = last.iter().enumerate().fold((0usize, f32::NEG_INFINITY), |a, (i, &v)| if v > a.1 { (i, v) } else { a }).0 as i64;
            if next == EOS {
                finished = true;
                break;
            }
            ids.push(next);
            // (Stopping here also saves the rest of the decoding, the slowest part.)
            if self.looping(&ids[1..]) {
                return Err(OcrError::Inference("formula model repeats itself".into()));
            }
        }
        // Without the end token the LaTeX is cut off: a loop with small variations
        // ("Q=0.810,~Q=0.810,~…"), never a whole formula.
        if !finished {
            return Err(OcrError::Inference(format!("formula model did not finish within {MAX_TOKENS} tokens")));
        }
        Ok(tidy_latex(&self.decode(&ids[1..])))
    }
}

/// Remove the token spacing of the model output ("\mathrm { F F N }" ->
/// "\mathrm{FFN}") while keeping spaces that separate a command from a letter.
pub fn tidy_latex(s: &str) -> String {
    let toks: Vec<&str> = s.split_whitespace().collect();
    let mut out = String::with_capacity(s.len());
    for (i, t) in toks.iter().enumerate() {
        if i > 0 {
            let prev = toks[i - 1];
            let prev_is_cmd = prev.starts_with('\\') && prev.len() > 1 && prev[1..].chars().all(|c| c.is_ascii_alphabetic());
            if prev_is_cmd && t.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) {
                out.push(' ');
            }
        }
        out.push_str(t);
    }
    out
}

/// Split a trailing equation number: "... \qquad (2)" -> ("...", Some("2")).
pub fn split_equation_number(latex: &str) -> (String, Option<String>) {
    // "\mathrm{(1)}" and "\text{(1)}" wrap the number in a text command.
    let unwrapped;
    let mut s = latex.trim_end();
    for cmd in ["\\mathrm{", "\\text{", "\\textrm{"] {
        if let Some(i) = s.rfind(cmd)
            && s.ends_with(")}")
            && s[i + cmd.len()..].starts_with('(')
        {
            unwrapped = format!("{}{}", &s[..i], &s[i + cmd.len()..s.len() - 1]);
            s = unwrapped.as_str();
            break;
        }
    }
    if let Some(open) = s.rfind('(')
        && s.ends_with(')')
    {
        let num = &s[open + 1..s.len() - 1];
        if !num.is_empty() && num.len() <= 6 && num.chars().all(|c| c.is_ascii_alphanumeric() || c == '.') && num.chars().any(|c| c.is_ascii_digit()) {
            let mut body = s[..open].trim_end().to_string();
            // Drop the spacing that pushed the number to the margin (and the plain TeX
            // "\eqno", which the MathML conversion does not know).
            loop {
                let before = body.len();
                for sp in ["\\qquad", "\\quad", "\\space", "\\,", "\\;", "\\:", "~", "\\ ", "\\hfill{}", "{\\hfill}", "\\hfill", "\\eqno", "\\leqno"] {
                    if let Some(b) = body.strip_suffix(sp) {
                        body = b.trim_end().to_string();
                    }
                }
                if let Some(i) = body.rfind("\\hspace")
                    && body.ends_with('}')
                {
                    body = body[..i].trim_end().to_string();
                }
                if body.len() == before {
                    break;
                }
            }
            // Only a number preceded by spacing is an equation number.
            if body.len() < s[..open].trim_end().len() {
                return (body, Some(num.to_string()));
            }
        }
    }
    (latex.to_string(), None)
}

/// LaTeX that cannot be a reading of a formula image, where the image is better:
/// macro definitions ("\newcommand{\de}{\delta}…"; an image never shows one), or
/// commands applied to nothing ("\dot{~}\dot{~}\dot{~}", "\mathrm{~}\mathrm{~}…": the
/// leftovers of a loop). Loops the decoder ends by itself are caught here; see also
/// `Pix2TextMfr::looping`. Also LaTeX no renderer takes: braces that do not pair up
/// ("…}},~(1)}}", a row "{\}"), and the text accents that LaTeX refuses in math
/// ("\d{Defined\;as…}": prose the model took for a formula).
pub fn garbled(latex: &str) -> bool {
    const DEFINITIONS: [&str; 5] = ["newcommand", "renewcommand", "providecommand", "def", "let"];
    const TEXT_ACCENTS: [&str; 9] = ["b", "c", "d", "H", "k", "r", "t", "u", "v"];
    if unbalanced(latex) {
        return true;
    }
    let mut empty = 0;
    let mut rest = latex;
    while let Some(i) = rest.find('\\') {
        rest = &rest[i + 1..];
        let name_len = rest.find(|c: char| !c.is_ascii_alphabetic()).unwrap_or(rest.len());
        if name_len == 0 {
            // "\\", "\{", "\,": skip the escaped character.
            rest = rest.get(rest.chars().next().map_or(0, char::len_utf8)..).unwrap_or("");
            continue;
        }
        let name = &rest[..name_len];
        if DEFINITIONS.contains(&name) || TEXT_ACCENTS.contains(&name) {
            return true;
        }
        rest = &rest[name_len..];
        if let Some(arg) = rest.trim_start().strip_prefix('{')
            && let Some(group) = group_body(arg)
            && blank(group)
        {
            empty += 1;
        }
    }
    empty >= 3
}

/// Braces (not "\{" or "\}") that close a group never opened or leave one open.
fn unbalanced(s: &str) -> bool {
    let mut depth = 0i32;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                chars.next();
            }
            '{' => depth += 1,
            '}' if depth == 0 => return true,
            '}' => depth -= 1,
            _ => {}
        }
    }
    depth != 0
}

/// The text of a brace group up to its closing brace (`s` starts after the opening one).
fn group_body(s: &str) -> Option<&str> {
    let mut depth = 0usize;
    let mut escaped = false;
    for (i, c) in s.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '{' => depth += 1,
            '}' if depth == 0 => return Some(&s[..i]),
            '}' => depth -= 1,
            _ => {}
        }
    }
    None
}

/// Nothing but braces and spacing ("{~}", "{{\,}}").
fn blank(s: &str) -> bool {
    let mut rest = s.trim_start_matches(|c: char| c == '{' || c == '}' || c == '~' || c.is_whitespace());
    while !rest.is_empty() {
        let Some(r) = ["\\qquad", "\\quad", "\\,", "\\;", "\\:", "\\!", "\\ "].iter().find_map(|sp| rest.strip_prefix(sp)) else { return false };
        rest = r.trim_start_matches(|c: char| c == '{' || c == '}' || c == '~' || c.is_whitespace());
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tidies_spacing() {
        assert_eq!(tidy_latex("\\mathrm { F F N } ( x ) = \\operatorname* { m a x } ( 0 , x W _ { 1 } )"), "\\mathrm{FFN}(x)=\\operatorname*{max}(0,xW_{1})");
        assert_eq!(tidy_latex("\\cdot x"), "\\cdot x");
    }

    #[test]
    fn splits_numbers() {
        let (b, n) = split_equation_number("W_{2}+b_{2}\\qquad\\qquad(2)");
        assert_eq!((b.as_str(), n.as_deref()), ("W_{2}+b_{2}", Some("2")));
        let (b, n) = split_equation_number("\\frac{a}{b})V\\hspace{2cm}(1)");
        assert_eq!((b.as_str(), n.as_deref()), ("\\frac{a}{b})V", Some("1")));
        assert_eq!(split_equation_number("f(x)").1, None);
        let (b, n) = split_equation_number("V\\space\\space\\quad\\quad\\mathrm{(1)}");
        assert_eq!((b.as_str(), n.as_deref()), ("V", Some("1")));
        let (b, n) = split_equation_number("d=\\int_{V}\\rho\\,dV,\\eqno(1)");
        assert_eq!((b.as_str(), n.as_deref()), ("d=\\int_{V}\\rho\\,dV,", Some("1")));
        let (b, n) = split_equation_number("y=x.\\hfill{}~~~~(17)");
        assert_eq!((b.as_str(), n.as_deref()), ("y=x.", Some("17")));
        let (b, n) = split_equation_number("y=x,\\hfill\\quad(A2)");
        assert_eq!((b.as_str(), n.as_deref()), ("y=x,", Some("A2")));
        let (b, n) = split_equation_number("y=x\\hfill{\\hfill}\\hfill{\\hfill}\\hfill(6)");
        assert_eq!((b.as_str(), n.as_deref()), ("y=x", Some("6")));
    }

    #[test]
    fn finds_repeated_tails() {
        // A block of 4 tokens 8 times over.
        let mut ids = vec![5, 6, 7];
        for _ in 0..8 {
            ids.extend([10, 11, 12, 13]);
        }
        assert_eq!(repeated_tail(&ids), Some(&[10, 11, 12, 13][..]));
        // 7 times is not yet a loop.
        assert_eq!(repeated_tail(&ids[4..]), None);
        // One token 8 times.
        assert_eq!(repeated_tail(&[1, 9, 9, 9, 9, 9, 9, 9, 9]), Some(&[9][..]));
        // Repeats with variations, and short outputs.
        assert_eq!(repeated_tail(&[1, 2, 1, 2, 1, 3, 1, 2, 1, 2, 1, 2, 1, 2, 1, 2]), None);
        assert_eq!(repeated_tail(&[1, 2]), None);
        // Blocks longer than 12 tokens are not looked for.
        let long: Vec<i64> = (0..8).flat_map(|_| 0..13).collect();
        assert_eq!(repeated_tail(&long), None);
        // What the repeated block writes (a made-up vocabulary).
        let vocab = ["\\mathrm", "{~}", "{{}}", "&", "\\swarrow", "0", "~", "\\", "quad", "\\,"];
        let decode = |t: &[i64]| t.iter().map(|&i| vocab[i as usize]).collect::<String>();
        assert!(loop_block(&[0, 1], decode));
        assert!(loop_block(&[2, 3], decode));
        assert!(loop_block(&[4], decode));
        assert!(!loop_block(&[5, 3], decode));
        assert!(!loop_block(&[6], decode));
        assert!(!loop_block(&[9, 6], decode));
        // "\quad" found from its second token: "quad\".
        assert!(!loop_block(&[8, 7], decode));
    }

    #[test]
    fn detects_garbled_latex() {
        // Macro definitions.
        assert!(garbled("\\newcommand{\\de}{\\delta}\\newcommand{\\De}{\\Delta}"));
        assert!(garbled("\\renewcommand{\\arraystretch}{1.5}x"));
        assert!(garbled("\\def\\a{b}"));
        // Commands applied to nothing, three times or more.
        assert!(garbled("\\dot{x}_{\\mathrm{~\\dot{~}\\dot{~}\\dot{~}2}}"));
        assert!(garbled("x+y~}\\mathrm{~}\\mathrm{~}\\mathrm{ ~ }"));
        assert!(garbled("\\underline{{~}}\\underline{{\\,}}\\mathrm{\\quad}"));
        // Braces that do not pair up, and text accents in math.
        assert!(garbled("\\begin{array}{l}{{\\frac{a}{b}},~(1)}}\\\\{{c=d}}\\end{array}"));
        assert!(garbled("\\begin{array}{c}{a=b}\\\\{\\}\\\\{c=d}\\end{array}"));
        assert!(garbled("{\\frac{a}{b}"));
        assert!(garbled("\\begin{array}{l}{\\d{Some\\;words\\;here}}\\end{array}"));
        assert!(garbled("\\b,\\nu_{a}-\\chi^{2}\\c,"));
        // Legitimate formulas.
        for ok in [
            "\\mathrm{Re}=\\frac{\\rho uD}{\\eta}",
            "T_{\\mathrm{\\tiny~core}}-T_{\\mathrm{\\tiny~surf}}",
            "2\\mathrm{Fe}^{2+}+0.5\\mathrm{O}_{2}\\longleftrightarrow\\mathrm{2Fe}(\\mathrm{OH})_{3}",
            "\\left(\\begin{matrix}0&0&0&0\\\\0&0&0&0\\\\0&0&0&0\\end{matrix}\\right)",
            "\\begin{array}{lll}{{F=ma}}&{{}}&{{}}\\\\{{}}&{{}}&{{}}\\end{array}",
            "a\\,\\mathrm{m~s^{-1}}\\quad(\\mathrm{point~source})",
            "\\frac{}{x}+\\hfill{}y",
            "\\left.\\begin{cases}x&\\text{if }x>0\\\\0&\\text{otherwise}\\end{cases}\\right.",
            "\\letter",
            "\\left\\{\\begin{matrix}a\\\\b\\end{matrix}\\right.\\quad\\{x\\}",
            "\\dot{x}=\\delta\\,\\bar{u}+\\vec{v}\\cdot\\hat{n}\\\\{y}",
        ] {
            assert!(!garbled(ok), "{ok}");
        }
    }
}
