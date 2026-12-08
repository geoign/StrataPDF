//! The user's glossary: source terms and the Japanese to use for them.
//!
//! Written one entry per line as `source = 訳語` (or tab-separated, as pasted
//! from a spreadsheet); `#` starts a comment line. Only the entries that occur
//! in a paragraph are sent with it, and they are part of that paragraph's cache
//! key, so that editing the glossary retranslates only the paragraphs it touches.

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Term {
    pub source: String,
    pub target: String,
}

#[derive(Clone, Debug, Default)]
pub struct Glossary {
    pub terms: Vec<Term>,
}

/// A letter or digit of a word written with spaces (not CJK, where any
/// neighbour is a boundary).
fn word_char(c: char) -> bool {
    c.is_alphanumeric() && !matches!(c, '\u{3040}'..='\u{30ff}' | '\u{3400}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' | '\u{ff66}'..='\u{ff9f}')
}

/// `term` occurs in `text` as a whole word (or with a plural `s`/`es`). Case is
/// ignored unless the term has a capital letter.
pub fn occurs(text: &str, term: &str) -> bool {
    let exact = term.chars().any(char::is_uppercase);
    let fold = |c: char| if exact { c } else { c.to_lowercase().next().unwrap_or(c) };
    let t: Vec<char> = text.chars().map(fold).collect();
    let w: Vec<char> = term.chars().map(fold).collect();
    let (Some(&first), Some(&last)) = (w.first(), w.last()) else { return false };
    if w.len() > t.len() {
        return false;
    }
    (0..=t.len() - w.len()).any(|i| {
        if t[i..i + w.len()] != w[..] {
            return false;
        }
        if word_char(first) && i > 0 && word_char(t[i - 1]) {
            return false;
        }
        let mut end = i + w.len();
        if word_char(last) {
            // Plurals: dyke → dykes, flux → fluxes.
            if last.is_ascii_lowercase() || last.is_ascii_uppercase() {
                if t[end..].starts_with(&['e', 's']) && !t.get(end + 2).copied().is_some_and(word_char) {
                    end += 2;
                } else if t.get(end) == Some(&'s') {
                    end += 1;
                }
            }
            if t.get(end).copied().is_some_and(word_char) {
                return false;
            }
        }
        true
    })
}

impl Glossary {
    /// The entries of `text`, and the (1-based) numbers of lines that are not
    /// entries.
    pub fn parse(text: &str) -> (Glossary, Vec<usize>) {
        let mut terms: Vec<Term> = Vec::new();
        let mut bad = Vec::new();
        for (n, line) in text.lines().enumerate() {
            let l = line.trim();
            if l.is_empty() || l.starts_with('#') {
                continue;
            }
            let pair = l.split_once('\t').or_else(|| l.split_once('='));
            let Some((s, t)) = pair.map(|(s, t)| (s.split_whitespace().collect::<Vec<_>>().join(" "), t.trim().to_string())) else {
                bad.push(n + 1);
                continue;
            };
            if s.is_empty() || t.is_empty() {
                bad.push(n + 1);
                continue;
            }
            // A later line wins over an earlier one for the same term.
            terms.retain(|x| x.source != s);
            terms.push(Term { source: s, target: t });
        }
        (Glossary { terms }, bad)
    }

    pub fn is_empty(&self) -> bool {
        self.terms.is_empty()
    }

    /// The entries that occur in `text`.
    pub fn find(&self, text: &str) -> Vec<&Term> {
        self.terms.iter().filter(|t| occurs(text, &t.source)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_words_case_and_plurals() {
        assert!(occurs("vents at 1,200 m bsl on the wall", "bsl"));
        assert!(occurs("1,200 m BSL.", "bsl"));
        assert!(occurs("(bsl)", "bsl"));
        assert!(!occurs("absl and bslx", "bsl"));
        assert!(occurs("feeder dykes cut the lava", "dyke"));
        assert!(occurs("magma fluxes", "flux"));
        assert!(!occurs("dykeside", "dyke"));
        assert!(!occurs("the havre lavas", "Havre"));
        assert!(occurs("Havre caldera", "Havre"));
        assert!(occurs("above sea level (a.s.l.)", "a.s.l."));
        assert!(occurs("冷湧水域的群落由新种螺类主导", "冷湧水"));
        assert!(occurs("使用GPS数据", "GPS"));
    }

    #[test]
    fn parse_lines() {
        let (g, bad) = Glossary::parse("# depths\nbsl = 海面下\n\nmid-ocean  ridge\t中央海嶺\nno separator\n = 空\nbsl = 海面下（bsl）");
        assert_eq!(bad, vec![5, 6]);
        assert_eq!(g.terms, vec![
            Term { source: "mid-ocean ridge".into(), target: "中央海嶺".into() },
            Term { source: "bsl".into(), target: "海面下（bsl）".into() },
        ]);
        assert_eq!(g.find("at 900 m bsl along the Mid-Ocean Ridge").len(), 2);
    }
}
