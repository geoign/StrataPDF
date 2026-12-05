//! Hyphens at line ends: a word broken across lines ("volca-" / "nic") loses
//! its hyphen, a compound ("large-" / "scale") keeps it. The document's own
//! words decide: the joined or the hyphenated form written elsewhere on one
//! line. Without that evidence, lower-case English halves go by the built-in
//! word list (`ocrq`): a joined form that is a word is one word broken in two,
//! two words that do not join into one are a compound. Else whether both
//! halves are words of the document.

use std::collections::HashMap;

use crate::ocrq;
use crate::rich::{RichBlock, RichPage};

pub(super) fn is_hyphen(c: char) -> bool {
    matches!(c, '-' | '\u{2010}' | '\u{2011}' | '\u{00AD}')
}

/// Units that form compounds with a hyphen ("km-long", "m-thick").
const UNITS: [&str; 22] = ["km", "m", "cm", "mm", "µm", "kg", "g", "mg", "s", "h", "hr", "yr", "ka", "ma", "ga", "kyr", "myr", "pa", "mpa", "gpa", "hz", "ppm"];

/// Prefixes and first syllables that the word list has as words of their own
/// ("geo", "micro", "under", "con"), but that before a line-end hyphen mostly
/// begin one longer word, closed up in English ("geo-" / "chronological",
/// "under-" / "taken"), which the 1934 list may lack.
const PREFIXES: [&str; 46] = [
    "aero", "ana", "auto", "carbo", "con", "dis", "electro", "fore", "geo", "hetero", "homo", "hydro", "hydroxy", "hyper", "hypo", "infra", "inter", "iso", "litho", "macro",
    "meta", "micro", "mono", "neo", "nitro", "ortho", "out", "over", "oxy", "para", "per", "photo", "poly", "pro", "proto", "pseudo", "pyro", "radio", "silico", "sub",
    "super", "tele", "thermo", "thio", "ultra", "under",
];

/// A word of the built-in English list, with its inflections and British
/// spellings; not the compounds that `ocrq`'s own check also accepts
/// ("timescale" is no word of it, so "time-scale" keeps its hyphen).
fn listed(w: &str) -> bool {
    let known = |w: &str| ocrq::known1(w) || ocrq::american(w).iter().any(|a| ocrq::known1(a));
    if known(w) {
        return true;
    }
    // A doubled "l" or "s" before an ending ("modelling", "controlled", "degassing"),
    // which the list's inflections do not undo, and "-og" for its "-ogue" ("analog").
    let doubled = ["ing", "ed", "er", "ers"].iter().any(|e| {
        w.strip_suffix(e).is_some_and(|stem| (stem.ends_with("ll") || stem.ends_with("ss")) && known(&format!("{}{e}", &stem[..stem.len() - 1])))
    });
    doubled || ["og", "ogs"].iter().any(|e| w.strip_suffix(e).is_some_and(|stem| known(&format!("{stem}ogue{}", &e[2..]))))
}

#[derive(Default)]
pub(super) struct Lexicon {
    words: HashMap<String, u32>,
}

impl Lexicon {
    /// Words of all pages, except the halves of words broken at a line end.
    pub(super) fn build<'a>(pages: impl Iterator<Item = &'a RichPage>) -> Lexicon {
        let mut words: HashMap<String, u32> = HashMap::new();
        for p in pages {
            for b in &p.blocks {
                let RichBlock::Text { lines, .. } = b else { continue };
                let mut broken_start = false;
                for l in lines {
                    let t = l.text();
                    let toks: Vec<&str> = t.split_whitespace().collect();
                    let broken_end = t.trim_end().ends_with(is_hyphen);
                    for (i, tok) in toks.iter().enumerate() {
                        if (i == 0 && broken_start) || (i + 1 == toks.len() && broken_end) {
                            continue;
                        }
                        let w: String = tok.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase();
                        if w.chars().filter(|c| c.is_alphabetic()).count() < 2 {
                            continue;
                        }
                        *words.entry(w.clone()).or_default() += 1;
                        if w.contains(is_hyphen) {
                            for part in w.split(is_hyphen) {
                                if part.chars().count() >= 2 {
                                    *words.entry(part.to_string()).or_default() += 1;
                                }
                            }
                        }
                    }
                    broken_start = broken_end;
                }
            }
        }
        Lexicon { words }
    }

    fn has(&self, w: &str) -> bool {
        self.words.contains_key(w)
    }

    /// The word, or a form of it (plural, past, gerund), is in the document.
    fn has_form(&self, w: &str) -> bool {
        self.has(w)
            || ["s", "es", "ed", "d", "ing"].iter().any(|e| self.has(&format!("{w}{e}")))
            || ["s", "es"].iter().any(|e| w.strip_suffix(e).is_some_and(|b| b.chars().count() >= 3 && self.has(b)))
    }

    /// Case-insensitive `has`, for callers outside this module.
    pub(super) fn has_word(&self, w: &str) -> bool {
        self.has(&w.to_lowercase())
    }

    /// Whether "a-" at a line end and "b" at the start of the next line form a
    /// hyphenated compound (keep the hyphen) rather than one word broken in two.
    pub(super) fn keep_hyphen(&self, a: &str, b: &str) -> bool {
        // Capitals and digits before the hyphen ("NE–SW-", "3D-", "pre-Miocene" after
        // "Mid-"), a unit ("km-long") or a capital after it: a compound, not a break.
        let capitals = a.chars().all(|c| c.is_uppercase() || c.is_ascii_digit());
        let unit = UNITS.contains(&a.to_lowercase().as_str());
        let capitalised = b.chars().next().is_some_and(char::is_uppercase);
        // The word list is lower-case ASCII: names, symbols and accented words
        // keep to the document's evidence.
        let plain = a.bytes().chain(b.bytes()).all(|c| c.is_ascii_lowercase());
        let a = a.to_lowercase();
        let b = b.to_lowercase();
        if a.is_empty() || b.is_empty() {
            return false;
        }
        if self.has(&format!("{a}-{b}")) {
            return true;
        }
        if self.has_form(&format!("{a}{b}")) {
            return false;
        }
        // Without the document's evidence, a joined form that is a word
        // ("inter-" / "action", "ma-" / "genta" after the unit Ma).
        if plain && listed(&format!("{a}{b}")) {
            return false;
        }
        if capitals || unit || capitalised {
            return true;
        }
        // Both halves are words of three letters or more ("time-scale"), not
        // syllables ("infor-mation", "be-cause"): of the document, or of the
        // word list where they do not join into a word of it ("high-" /
        // "resolution"; not after a prefix, "geo-" / "chronological").
        let halves = a.chars().count() >= 3 && b.chars().count() >= 3;
        halves && ((self.has_form(&a) && self.has_form(&b)) || (plain && !PREFIXES.contains(&a.as_str()) && listed(&a) && listed(&b)))
    }
}

/// The letters before a trailing hyphen ("volca" of "…the volca-").
pub(super) fn word_before_hyphen(s: &str) -> Option<&str> {
    let t = s.trim_end();
    let body = t.strip_suffix(is_hyphen)?;
    let start = body.rfind(|c: char| !c.is_alphanumeric()).map_or(0, |i| i + body[i..].chars().next().unwrap().len_utf8());
    let w = &body[start..];
    (!w.is_empty() && w.chars().last().is_some_and(char::is_alphabetic)).then_some(w)
}

/// The leading letters and digits of a line or paragraph, in any case.
pub(super) fn word_after_any(s: &str) -> Option<&str> {
    let t = s.trim_start();
    let end = t.find(|c: char| !c.is_alphanumeric()).unwrap_or(t.len());
    (end > 0).then(|| &t[..end])
}

/// The leading letters of a line or paragraph that starts in lowercase.
pub(super) fn word_after(s: &str) -> Option<&str> {
    let t = s.trim_start();
    if !t.chars().next().is_some_and(char::is_lowercase) {
        return None;
    }
    let end = t.find(|c: char| !c.is_alphanumeric()).unwrap_or(t.len());
    Some(&t[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lex(words: &[&str]) -> Lexicon {
        Lexicon { words: words.iter().map(|w| (w.to_string(), 1)).collect() }
    }

    #[test]
    fn hyphens() {
        let l = lex(&["volcanic", "large-scale", "large", "scale", "time", "information", "for", "be", "cause"]);
        assert!(!l.keep_hyphen("volca", "nic"));
        assert!(l.keep_hyphen("large", "scale"));
        assert!(!l.keep_hyphen("infor", "mation"));
        assert!(!l.keep_hyphen("be", "cause"));
        let l = lex(&["time", "scale"]);
        assert!(l.keep_hyphen("time", "scale"));
        assert!(l.keep_hyphen("km", "long"));
        assert!(l.keep_hyphen("SW", "trending"));
        assert!(l.keep_hyphen("pre", "Miocene"));
        assert!(!lex(&["volcanic"]).keep_hyphen("Volca", "nic"));
        assert_eq!(word_before_hyphen("the volca- "), Some("volca"));
        assert_eq!(word_before_hyphen("pre-"), Some("pre"));
        assert_eq!(word_before_hyphen("1980-"), None);
        assert_eq!(word_after("nic rocks"), Some("nic"));
        assert_eq!(word_after("Nic"), None);
    }

    #[test]
    fn the_word_list_decides_where_the_document_does_not() {
        let none = lex(&[]);
        // Two words that do not join into one: a compound.
        assert!(none.keep_hyphen("high", "resolution"));
        assert!(none.keep_hyphen("time", "scale"));
        assert!(none.keep_hyphen("flood", "basalt"));
        // One word broken in two, also where its halves are words of the document;
        // British doubled consonants and "-og" for the list's "-ogue".
        assert!(!lex(&["inter", "action"]).keep_hyphen("inter", "action"));
        assert!(!none.keep_hyphen("volca", "nic"));
        assert!(!none.keep_hyphen("model", "ling"));
        assert!(!none.keep_hyphen("con", "trolled"));
        assert!(!none.keep_hyphen("degas", "sing"));
        assert!(!none.keep_hyphen("ana", "log"));
        // "ma" before a word is a syllable, not the unit Ma.
        assert!(!none.keep_hyphen("ma", "genta"));
        assert!(none.keep_hyphen("km", "long"));
        // After a prefix, two words of the list are no evidence of a compound.
        assert!(!none.keep_hyphen("geo", "chronological"));
        assert!(!none.keep_hyphen("under", "taken"));
        assert!(!none.keep_hyphen("oxy", "barometers"));
        // The document's own forms come first.
        assert!(lex(&["inter-action"]).keep_hyphen("inter", "action"));
        assert!(!lex(&["highresolution"]).keep_hyphen("high", "resolution"));
        // A name keeps to the document's evidence.
        assert!(!none.keep_hyphen("Yellow", "stone"));
    }
}
