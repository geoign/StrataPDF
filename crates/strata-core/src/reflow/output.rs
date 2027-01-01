//! Markdown and HTML serialisation of a [`ReflowDoc`].

use super::{Node, ReflowDoc, ReflowImage, Span};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Theme {
    Auto,
    Light,
    Dark,
}

pub struct HtmlOptions<'a> {
    pub theme: Theme,
    /// Show small page-number markers in the margin.
    pub page_markers: bool,
    /// How an image is referenced (URL, relative path or data URI).
    pub image_src: &'a dyn Fn(&ReflowImage) -> String,
    /// Extra CSS appended after the built-in style sheet.
    pub extra_css: &'a str,
    /// Side-by-side translation layout: these nodes get a row with an empty
    /// translation cell (`#tr-<node index>`) filled in later by script.
    pub bilingual: Option<&'a std::collections::HashSet<usize>>,
}

pub(super) fn esc_html(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            _ => o.push(c),
        }
    }
    o
}

/// An address as a browser reads it: tabs and line breaks inside it do not count, nor do
/// control characters and spaces around it ("java\tscript:" is a script).
pub(super) fn browser_url(url: &str) -> String {
    url.chars().filter(|c| !matches!(c, '\t' | '\n' | '\r')).collect::<String>().trim_matches(|c| c <= ' ').to_string()
}

/// What an address (see [`browser_url`]) has before its first ":", in lower case; `None`
/// for a relative one. "C:" of a Windows path counts as a scheme too.
pub(super) fn url_scheme(url: &str) -> Option<String> {
    let end = url.find([':', '/', '\\', '?', '#'])?;
    url[end..].starts_with(':').then(|| url[..end].to_ascii_lowercase())
}

/// An address that leads to another computer without naming a scheme ("//server/share").
/// A page opened from a file reads it as a Windows network path.
pub(super) fn is_network_path(url: &str) -> bool {
    url.starts_with(['/', '\\']) && url[1..].starts_with(['/', '\\'])
}

/// Whether a link of a document may become a link of the HTML: web and mail addresses,
/// and places relative to the document. A "javascript:" link would run in the page of the
/// text view, and a "file:" link makes Windows sign in to the server it names.
pub(super) fn link_allowed(url: &str) -> bool {
    let url = browser_url(url);
    match url_scheme(&url) {
        Some(s) => matches!(s.as_str(), "http" | "https" | "mailto" | "ftp" | "tel"),
        None => !is_network_path(&url),
    }
}

/// The relative address of an exported image for Markdown and HTML: `dir/id` with the
/// characters that end or break a link destination percent-encoded (a file name with
/// parentheses, "Krakatau (Indonesia)", cut the link at the first ")").
pub fn image_link(dir_name: &str, id: &str) -> String {
    let mut o = String::with_capacity(dir_name.len() + id.len() + 8);
    for c in format!("{dir_name}/{id}").chars() {
        match c {
            ' ' | '(' | ')' | '[' | ']' | '<' | '>' | '#' | '%' | '"' | '`' | '\\' | '?' => o.push_str(&format!("%{:02X}", c as u32)),
            c if (c as u32) < 0x20 => o.push_str(&format!("%{:02X}", c as u32)),
            c => o.push(c),
        }
    }
    o
}

/// Markdown's own characters escaped. `#`, `>`, `|` and list markers matter only at
/// the start of a line, where [`guard_line`] takes care of them; brackets only when
/// they could form a link; `<` only where a tag could start. `~` and `$` are escaped
/// because readers with strikethrough and math take "~10 km … ~20 km" and
/// "$5 and $10" for markup.
fn esc_md(s: &str) -> String {
    esc_md_in(s, s.contains("]("))
}

/// [`esc_md`] for a piece of a paragraph: `linkish` when the paragraph's text has "](",
/// which the pieces may meet at their ends ("[Note]" + "(see text)").
fn esc_md_in(s: &str, linkish: bool) -> String {
    let mut o = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\\' | '*' | '_' | '`' | '~' | '$' => {
                o.push('\\');
                o.push(c);
            }
            '<' if it.peek().is_some_and(|n| n.is_ascii_alphabetic() || matches!(n, '/' | '!' | '?')) => o.push_str("\\<"),
            '[' | ']' if linkish => {
                o.push('\\');
                o.push(c);
            }
            _ => o.push(c),
        }
    }
    o
}

/// A paragraph that a Markdown reader would take for a heading, a list item, a
/// quotation, a table row or a rule gets its first character escaped.
fn guard_line(s: &str) -> String {
    let t = s.trim_start();
    let Some(first) = t.chars().next() else { return s.to_string() };
    let rest: String = t.chars().skip(1).collect();
    let guard = match first {
        '#' | '>' | '|' => true,
        '-' | '+' | '*' | '=' | '~' => rest.is_empty() || rest.starts_with(char::is_whitespace) || t.chars().all(|c| c == first || c.is_whitespace()),
        c if c.is_ascii_digit() => {
            let digits = t.chars().take_while(|c| c.is_ascii_digit()).count();
            digits <= 9 && t[digits..].starts_with(['.', ')']) && (t[digits + 1..].is_empty() || t[digits + 1..].starts_with(char::is_whitespace))
        }
        _ => false,
    };
    if !guard {
        return s.to_string();
    }
    if first.is_ascii_digit() {
        let digits = t.chars().take_while(|c| c.is_ascii_digit()).count();
        format!("{}\\{}", &t[..digits], &t[digits..])
    } else {
        format!("\\{t}")
    }
}

/// Alt text of an image: the caption's words, cut at a word before 100 characters.
fn alt_text(caption: &[Span], fallback: &str) -> String {
    let p = plain(caption).replace(['[', ']', '"', '\n'], " ");
    let p = p.split_whitespace().collect::<Vec<_>>().join(" ");
    if p.is_empty() {
        return fallback.to_string();
    }
    if p.chars().count() <= 100 {
        return p;
    }
    let mut cut = String::new();
    for w in p.split(' ') {
        if cut.chars().count() + w.chars().count() > 96 {
            break;
        }
        cut.push_str(w);
        cut.push(' ');
    }
    format!("{}…", cut.trim_end())
}

/// The cells of a table's rows (tab-separated) when the rows agree on a number of
/// columns; a longer row folds its surplus into the last cell, a shorter one is padded.
/// (Rows that all have the same number of cells are a grid cut at the table's own
/// columns, `table::grid_rows`: they may be as wide as tables of analyses are. Rows of
/// lines merely set side by side are trusted up to 12 columns.)
fn table_cells(rows: &[String]) -> Option<Vec<Vec<String>>> {
    if rows.len() < 2 {
        return None;
    }
    let cells: Vec<Vec<String>> = rows.iter().map(|r| r.replace('\u{AD}', "").split('\t').map(|c| c.trim().to_string()).collect()).collect();
    let mut counts: Vec<usize> = cells.iter().map(Vec::len).collect();
    counts.sort_unstable();
    let cols = counts[counts.len() / 2];
    let grid = counts[0] == counts[counts.len() - 1];
    if cols < 2 || (cols > 12 && !grid) || cells.iter().filter(|c| c.len() == cols).count() * 10 < cells.len() * 7 {
        return None;
    }
    Some(
        cells
            .into_iter()
            .map(|mut c| {
                if c.len() > cols {
                    let tail = c.split_off(cols - 1).join(" ");
                    c.push(tail);
                }
                c.resize(cols, String::new());
                c
            })
            .collect(),
    )
}

/// A row of a table shown as text (no grid): cells between " | ", without the empty
/// cells at its end.
fn fallback_row(r: &str) -> String {
    r.replace('\u{AD}', "").trim_end_matches('\t').replace('\t', " | ")
}

fn md_table(rows: &[String]) -> Option<String> {
    let cells = table_cells(rows)?;
    let mut o = String::new();
    for (i, r) in cells.iter().enumerate() {
        o.push('|');
        for c in r {
            o.push(' ');
            o.push_str(&esc_md(c).replace('|', "\\|"));
            o.push_str(" |");
        }
        o.push('\n');
        if i == 0 {
            o.push('|');
            for _ in r {
                o.push_str(" --- |");
            }
            o.push('\n');
        }
    }
    o.push('\n');
    Some(o)
}

/// A caption without its own bold and italic, for wrapping in the caption's markers.
fn unstyled(spans: &[Span]) -> Vec<Span> {
    spans
        .iter()
        .cloned()
        .map(|mut s| {
            s.style.bold = false;
            s.style.italic = false;
            s
        })
        .collect()
}

/// The number a list item opens with ("3. ", "3) ", "(3) ") and the text after it.
fn list_number(t: &str) -> Option<(String, &str)> {
    let t = t.trim_start();
    let (num, rest) = if let Some(r) = t.strip_prefix('(') {
        let n = r.chars().take_while(|c| c.is_ascii_digit()).count();
        (&r[..n], r[n..].strip_prefix(')')?)
    } else {
        let n = t.chars().take_while(|c| c.is_ascii_digit()).count();
        (&t[..n], t[n..].strip_prefix(['.', ')'])?)
    };
    if num.is_empty() || num.len() > 3 || !rest.starts_with(char::is_whitespace) {
        return None;
    }
    Some((num.to_string(), rest.trim_start()))
}

fn strip_marker(spans: &[Span]) -> Vec<Span> {
    let mut v = spans.to_vec();
    if let Some(first) = v.first_mut() {
        let t = first.text.trim_start();
        let t = t.strip_prefix(['•', '·', '▪', '●', '◦', '‣', '–', '・']).unwrap_or(t);
        first.text = t.trim_start().to_string();
    }
    v
}

pub fn spans_html(spans: &[Span]) -> String {
    spans_html_in(spans, false)
}

/// `vertical`: half-width letters, digits and symbols marked up for vertical writing.
fn spans_html_in(spans: &[Span], vertical: bool) -> String {
    let mut o = String::new();
    for s in spans {
        if s.style.math
            && let Some(m) = latex_to_mathml_inline(&s.text)
        {
            o.push_str(&m);
            continue;
        }
        let mut t = if vertical { super::tate::vertical_html(&s.text) } else { esc_html(&s.text) };
        if s.style.mono {
            t = format!("<code>{t}</code>");
        }
        if s.style.italic {
            t = format!("<em>{t}</em>");
        }
        if s.style.bold {
            t = format!("<strong>{t}</strong>");
        }
        if s.style.sup {
            t = format!("<sup>{t}</sup>");
        } else if s.style.sub {
            t = format!("<sub>{t}</sub>");
        }
        if let Some(l) = s.link.as_ref().filter(|l| link_allowed(l)) {
            t = format!("<a href=\"{}\">{t}</a>", esc_html(l));
        }
        o.push_str(&t);
    }
    o
}

/// Punctuation that opens an emphasised run is always written outside the markers:
/// "*,*", "**, Name**" and "*. Journal*" are no emphasis to a Markdown reader.
fn opening_punct(c: char) -> bool {
    matches!(c, '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}' | '*' | '†' | '‡' | '§')
}

/// Unicode punctuation and symbols (general categories P and S) as far as documents use
/// them. CommonMark's flanking rules treat these specially: an emphasis marker between a
/// letter and one of them neither opens nor closes ("**語（注）**続き" stays literal).
fn md_punct(c: char) -> bool {
    c.is_ascii_punctuation()
        || matches!(c as u32,
            0xA1..=0xA9 | 0xAB | 0xAC | 0xAE..=0xB1 | 0xB4 | 0xB6..=0xB8 | 0xBB | 0xBF | 0xD7 | 0xF7
            | 0x2010..=0x2027 | 0x2030..=0x205E | 0x207A..=0x207E | 0x208A..=0x208E | 0x20A0..=0x20C0
            | 0x2103 | 0x2109 | 0x2116 | 0x2122 | 0x2190..=0x245F | 0x2500..=0x2775 | 0x2794..=0x2BFF
            | 0x2E00..=0x2E7F | 0x3001..=0x3003 | 0x3008..=0x3020 | 0x3030 | 0x303D | 0x30A0 | 0x30FB
            | 0xFE10..=0xFE19 | 0xFE30..=0xFE6B | 0xFF01..=0xFF0F | 0xFF1A..=0xFF20 | 0xFF3B..=0xFF40
            | 0xFF5B..=0xFF65 | 0xFFE0..=0xFFEE)
}

pub fn spans_md(spans: &[Span]) -> String {
    let mut o = String::new();
    // Brackets are escaped wherever the text could form a link, across spans too.
    let linkish = spans.iter().map(|s| s.text.as_str()).collect::<String>().contains("](");
    let mut i = 0;
    while i < spans.len() {
        let s = &spans[i];
        if s.style.math {
            let t = s.text.as_str();
            let core = t.trim();
            if core.is_empty() {
                o.push_str(t);
            } else {
                o.push_str(&format!("{}${core}${}", &t[..t.len() - t.trim_start().len()], &t[t.trim_end().len()..]));
            }
            i += 1;
            continue;
        }
        // Spans with the same emphasis and link are written as one run: markers for each
        // span would touch ("*a**b*", "**a****b**") and read as other emphasis. Links to
        // pages of the PDF are not written, so they do not split a run.
        fn link(s: &Span) -> Option<&str> {
            s.link.as_deref().filter(|l| !l.starts_with('#'))
        }
        let mut j = i + 1;
        while j < spans.len()
            && !spans[j].style.math
            && spans[j].style.bold == s.style.bold
            && spans[j].style.italic == s.style.italic
            && link(&spans[j]) == link(s)
        {
            j += 1;
        }
        md_run(&mut o, &spans[i..j], spans.get(j), linkish);
        i = j;
    }
    o
}

/// One run of spans that share emphasis and link, appended to `o`; `next` is the span after
/// the run. Spaces at both ends go outside the markers, and so does punctuation (or a
/// superscript, subscript or code) where a marker next to it would not open or close
/// because the text on its other side is a letter or another marker.
fn md_run(o: &mut String, run: &[Span], next: Option<&Span>, linkish: bool) {
    let atoms: Vec<(char, usize)> = run.iter().enumerate().flat_map(|(k, s)| s.text.chars().map(move |c| (c, k))).collect();
    let wrapped = |k: usize| run[k].style.sup || run[k].style.sub || run[k].style.mono;
    let punct = |x: &(char, usize)| md_punct(x.0) || wrapped(x.1);
    let marks = run[0].style.bold || run[0].style.italic;
    let (mut a, mut b) = (0, atoms.len());
    while a < b && atoms[a].0.is_whitespace() {
        a += 1;
    }
    while b > a && atoms[b - 1].0.is_whitespace() {
        b -= 1;
    }
    let mut emph = false;
    if marks && atoms[a..b].iter().any(|x| x.0.is_alphanumeric()) {
        let (a0, b0) = (a, b);
        while a < b && (opening_punct(atoms[a].0) || atoms[a].0.is_whitespace()) {
            a += 1;
        }
        // An opening marker after a letter (or after another marker, which joins it into
        // one run) opens only before a letter.
        let prev = if a > 0 { Some(atoms[a - 1].0) } else { o.chars().last() };
        if prev.is_some_and(|p| !p.is_whitespace() && (!md_punct(p) || p == '*')) {
            while a < b && (punct(&atoms[a]) || atoms[a].0.is_whitespace()) {
                a += 1;
            }
        }
        let after = if b < atoms.len() { Some(atoms[b].0) } else { next.and_then(|n| n.text.chars().next()) };
        let next_marks = b == atoms.len() && next.is_some_and(|n| (n.style.bold || n.style.italic) && !n.style.math);
        if after.is_some_and(|c| !c.is_whitespace() && (!md_punct(c) || next_marks)) {
            while b > a && (punct(&atoms[b - 1]) || atoms[b - 1].0.is_whitespace()) {
                b -= 1;
            }
        }
        emph = atoms[a..b].iter().any(|x| x.0.is_alphanumeric());
        if !emph {
            (a, b) = (a0, b0);
        }
    }
    md_chunks(o, &atoms[..a], run, marks, linkish);
    let mut t = String::new();
    md_chunks(&mut t, &atoms[a..b], run, marks && !emph, linkish);
    if emph {
        if run[0].style.italic {
            t = format!("*{t}*");
        }
        if run[0].style.bold {
            t = format!("**{t}**");
        }
    }
    // Links to pages of the PDF mean nothing outside it.
    if let Some(l) = &run[0].link
        && !l.starts_with('#')
        && a < b
    {
        t = format!("[{t}]({})", l.replace(' ', "%20").replace('(', "%28").replace(')', "%29"));
    }
    o.push_str(&t);
    md_chunks(o, &atoms[b..], run, marks, linkish);
}

/// The characters `atoms` (each with the index of its span in `run`) as Markdown: escaped,
/// code in backticks, superscripts and subscripts in tags. With `marks`, superscripts and
/// subscripts left outside the run's markers carry the emphasis inside their tags, where
/// a marker always opens and closes ("<sub>**Obs**</sub>").
fn md_chunks(o: &mut String, atoms: &[(char, usize)], run: &[Span], marks: bool, linkish: bool) {
    let mut i = 0;
    while i < atoms.len() {
        let k = atoms[i].1;
        let mut j = i;
        while j < atoms.len() && atoms[j].1 == k {
            j += 1;
        }
        let text: String = atoms[i..j].iter().map(|x| x.0).collect();
        i = j;
        let core = text.trim();
        if core.is_empty() {
            o.push_str(&text);
            continue;
        }
        let st = &run[k].style;
        let mut t = if st.mono && core.chars().any(char::is_alphanumeric) {
            let start = core.find(|c: char| !(opening_punct(c) || c.is_whitespace())).unwrap_or(core.len());
            let (open, inner) = core.split_at(start);
            format!("{}`{}`", esc_md_in(open, linkish), inner.replace('`', "'"))
        } else {
            esc_md_in(core, linkish)
        };
        if marks && (st.sup || st.sub) && core.chars().any(char::is_alphanumeric) {
            if st.italic {
                t = format!("*{t}*");
            }
            if st.bold {
                t = format!("**{t}**");
            }
        }
        if st.sup {
            t = format!("<sup>{t}</sup>");
        } else if st.sub {
            t = format!("<sub>{t}</sub>");
        }
        o.push_str(&text[..text.len() - text.trim_start().len()]);
        o.push_str(&t);
        o.push_str(&text[text.trim_end().len()..]);
    }
}

fn plain(spans: &[Span]) -> String {
    spans.iter().map(|s| s.text.as_str()).collect::<String>().trim().to_string()
}

/// Mostly Japanese text: kana in the paragraphs.
fn japanese(doc: &ReflowDoc) -> bool {
    doc.nodes.iter().any(|n| match n {
        Node::Paragraph { spans } => spans.iter().any(|s| s.text.chars().any(|c| matches!(c as u32, 0x3040..=0x30FF))),
        _ => false,
    })
}

/// The note above a page shown as an image, in the document's language.
/// The label of a table's text under its image, in the document's language.
fn table_text_label(ja: bool) -> &'static str {
    if ja { "表のテキスト" } else { "Table text" }
}

fn page_note(reason: &str, ja: bool) -> String {
    const SIDEWAYS: &str = "横向きに組まれたページ（表・図）";
    if ja {
        return if reason == SIDEWAYS { format!("{reason}を回転して画像で表示しています。") } else { format!("{reason}。OCR するまで画像で表示しています。") };
    }
    match reason {
        SIDEWAYS => "This page is set sideways (a table or a figure): shown as an image, turned upright.".to_string(),
        "テキスト層のないスキャンページ" => "This page is a scan without a text layer: shown as an image until it is OCRed.".to_string(),
        "文字コードを復元できないフォント（ToUnicode なし）" => "The fonts of this page carry no character codes (no ToUnicode): shown as an image until it is OCRed.".to_string(),
        "OCR テキスト層の品質が低いページ" => "The OCR text layer of this page reads poorly: shown as an image until it is OCRed again.".to_string(),
        other => format!("{other}: shown as an image until it is OCRed."),
    }
}

pub fn to_markdown(doc: &ReflowDoc, image_path: &dyn Fn(&ReflowImage) -> String) -> String {
    let mut o = String::new();
    let ja = japanese(doc);
    let mut in_list = false;
    for (ni, n) in doc.nodes.iter().enumerate() {
        let is_item = matches!(n, Node::ListItem { .. });
        // (A page starting inside a list keeps the list together: the marker goes
        // into the item, indented.)
        let page_in_list = in_list && matches!(n, Node::PageStart { .. }) && matches!(doc.nodes.get(ni + 1), Some(Node::ListItem { .. }));
        if in_list && !is_item && !page_in_list {
            o.push('\n');
        }
        in_list = is_item || page_in_list;
        match n {
            Node::PageStart { page } if page_in_list => o.push_str(&format!("  <!-- page {} -->\n", page + 1)),
            Node::PageStart { page } => o.push_str(&format!("<!-- page {} -->\n\n", page + 1)),
            Node::Heading { level, spans } => o.push_str(&format!("{} {}\n\n", "#".repeat(*level as usize), spans_md(spans).trim())),
            Node::Paragraph { spans } => o.push_str(&format!("{}\n\n", guard_line(spans_md(spans).trim()))),
            Node::ListItem { spans } => {
                let t = spans_md(&strip_marker(spans));
                match list_number(t.trim()) {
                    Some((n, rest)) => o.push_str(&format!("{n}. {rest}\n")),
                    None => o.push_str(&format!("- {}\n", t.trim())),
                }
            }
            Node::Figure { image, caption } => {
                let img = &doc.images[*image];
                o.push_str(&format!("![{}]({})\n\n", alt_text(caption, "figure"), image_path(img)));
                let c = spans_md(&unstyled(caption));
                if !c.trim().is_empty() {
                    o.push_str(&format!("*{}*\n\n", c.trim()));
                }
            }
            Node::Table { image, caption, rows } => {
                let img = &doc.images[*image];
                let c = spans_md(&unstyled(caption));
                if !c.trim().is_empty() {
                    o.push_str(&format!("**{}**\n\n", c.trim()));
                }
                o.push_str(&format!("![{}]({})\n\n", alt_text(caption, "table"), image_path(img)));
                match md_table(rows) {
                    Some(t) => o.push_str(&t),
                    None if !rows.is_empty() => {
                        o.push_str(&format!("<details><summary>{}</summary>\n\n```text\n", table_text_label(ja)));
                        for r in rows {
                            o.push_str(&fallback_row(r));
                            o.push('\n');
                        }
                        o.push_str("```\n\n</details>\n\n");
                    }
                    None => {}
                }
            }
            Node::Footnote { spans } => o.push_str(&format!("<small>{}</small>\n\n", spans_md(spans).trim())),
            Node::Html { md, .. } => o.push_str(&format!("{}\n\n", md.trim_end())),
            Node::PageImage { image, reason } => {
                o.push_str(&format!("> [!NOTE]\n> {}\n\n![page]({})\n\n", page_note(reason, ja), image_path(&doc.images[*image])));
            }
            Node::Formula { image, text, latex, number } => match latex {
                Some(l) => match number {
                    // (LaTeX with a "\tag" of its own gets no second one.)
                    Some(n) if !l.contains("\\tag") => o.push_str(&format!("$$\n{l} \\tag{{{n}}}\n$$\n\n")),
                    _ => o.push_str(&format!("$$\n{l}\n$$\n\n")),
                },
                None => o.push_str(&format!("![{}]({})\n\n", text.replace(['[', ']', '\n'], " ").trim(), image_path(&doc.images[*image]))),
            },
        }
    }
    o
}

const CSS: &str = r#"
:root { --bg:#fbfaf7; --fg:#1d1d1f; --muted:#6b6b70; --rule:#dddad2; --link:#1f5fbf; --card:#ffffff; --pm:#b5b1a6; --hover:rgba(0,0,0,.035); }
@media (prefers-color-scheme: dark) { :root:not(.light) { --bg:#1b1c1f; --fg:#e3e1dc; --muted:#9a988f; --rule:#34353a; --link:#8ab4f8; --card:#26272b; --pm:#5d5e63; --hover:rgba(255,255,255,.04); } }
:root.dark { --bg:#1b1c1f; --fg:#e3e1dc; --muted:#9a988f; --rule:#34353a; --link:#8ab4f8; --card:#26272b; --pm:#5d5e63; --hover:rgba(255,255,255,.04); }
/* Fonts; the viewer replaces these with the user's choice. */
:root { --font-body: "Charis SIL", "Cambria", "Georgia", "StrataPDF Noto Serif JP", "Noto Serif JP", "Noto Serif CJK JP", "Source Han Serif JP", "BIZ UDPMincho", "Yu Mincho", serif; --font-ja: "StrataPDF Noto Serif JP", "Noto Serif JP", "Noto Serif CJK JP", "Source Han Serif JP", "BIZ UDPMincho", "Yu Mincho", serif; --font-head: "Segoe UI", "StrataPDF Noto Sans JP", "Noto Sans JP", "Noto Sans CJK JP", "Source Han Sans JP", "BIZ UDPGothic", "Yu Gothic", sans-serif; }
html { background: var(--bg); color: var(--fg); }
body { margin: 0; font-family: var(--font-body); font-size: 17px; line-height: 1.7; }
main { max-width: 46em; margin: 0 auto; padding: 2.5em 1.5em 6em; position: relative; }
h1, h2, h3, h4, h5, h6 { font-family: var(--font-head); line-height: 1.35; margin: 1.6em 0 .6em; }
h1 { font-size: 1.7em; } h2 { font-size: 1.35em; } h3 { font-size: 1.15em; } h4, h5, h6 { font-size: 1em; }
p { margin: 0 0 .9em; text-align: justify; hyphens: auto; }
/* Long URLs and identifiers wrap instead of widening the page. */
p, li, figcaption, h1, h2, h3, h4, h5, h6 { overflow-wrap: anywhere; }
a { color: var(--link); text-decoration: none; } a:hover { text-decoration: underline; }
sup, sub { font-size: .72em; line-height: 0; }
figure { margin: 1.6em 0; text-align: center; }
figure img { max-width: 100%; height: auto; background: #fff; border-radius: 4px; box-shadow: 0 0 0 1px var(--rule); }
figcaption { color: var(--muted); font-size: .9em; text-align: left; margin-top: .5em; }
figure.table figcaption { margin: 0 0 .5em; }
details { text-align: left; font-size: .85em; color: var(--muted); margin-top: .4em; }
details pre { white-space: pre-wrap; background: var(--card); padding: .8em; border-radius: 4px; }
details table { border-collapse: collapse; margin: .4em auto; color: var(--fg); }
details th, details td { border: 1px solid var(--rule); padding: .15em .5em; text-align: left; vertical-align: top; }
.formula { text-align: center; margin: 1.2em 0; position: relative; overflow-x: auto; }
.formula math { font-size: 1.1em; }
.eqno { position: absolute; right: 0; top: 50%; transform: translateY(-50%); color: var(--muted); }
p.fn { font-size: .82em; color: var(--muted); border-top: 1px solid var(--rule); padding-top: .4em; }
.note { font: 13px "Segoe UI", "Yu Gothic UI", sans-serif; color: var(--muted); border-left: 3px solid #e0a030; padding: .3em .7em; margin-bottom: .6em; text-align: left; }
.formula img { max-width: 100%; }
:root.dark .formula img { filter: invert(.88) hue-rotate(180deg); }
@media (prefers-color-scheme: dark) { :root:not(.light) .formula img { filter: invert(.88) hue-rotate(180deg); } }
ul, ol { padding-left: 1.6em; } li { margin: .2em 0; }
.pm { position: absolute; left: -2.2em; font: 11px "Segoe UI", sans-serif; color: var(--pm); cursor: pointer; user-select: none; }
.pm:hover { color: var(--link); }
.pm-anchor { display: block; height: 0; }
/* Vertical writing (Japanese books). */
body.vertical { overflow-x: auto; overflow-y: hidden; }
body.vertical main { writing-mode: vertical-rl; max-width: none; height: calc(100vh - 5em); margin: 0; padding: 2.5em 3em; font-family: var(--font-ja); line-height: 1.9; }
body.vertical p { text-align: justify; margin: 0; }
/* Blocks of Markdown files. */
.md pre { white-space: pre-wrap; background: var(--card); padding: .8em 1em; border-radius: 4px; box-shadow: 0 0 0 1px var(--rule); line-height: 1.5; }
code { font-family: Consolas, "BIZ UDGothic", monospace; font-size: .9em; }
.md blockquote { margin: 0 0 .9em; padding: .1em 1em; border-left: 3px solid var(--rule); color: var(--muted); }
.md table { border-collapse: collapse; margin: 0 0 .9em; }
.md th, .md td { border: 1px solid var(--rule); padding: .3em .7em; }
.md img { max-width: 100%; height: auto; }
.md hr { border: 0; border-top: 1px solid var(--rule); margin: 1.6em 0; }
html:lang(ja) .md p { text-indent: 0; }
/* Half-width characters by kind (see tate.rs): one em box, or upright and stacked. */
body.vertical .tcy { text-combine-upright: all; }
body.vertical .up { text-orientation: upright; }
html:lang(ja) p { text-indent: 1em; }
html:lang(ja) p.fn { text-indent: 0; }
body.vertical .pm { position: static; display: inline-block; writing-mode: horizontal-tb; margin: 0 .3em; }
body.vertical figure img { max-height: 80vh; }
/* Side-by-side translation. */
main.bi-main { max-width: 96em; }
.bi { display: grid; grid-template-columns: minmax(0, 1fr) minmax(0, 1fr); column-gap: 2.4em; align-items: start; border-radius: 4px; }
.bi > .full { grid-column: 1 / -1; }
.bi:hover { background: var(--hover); }
.bi .tr { font-family: var(--font-ja); line-height: 1.85; }
/* Justifying Japanese with long Latin words stretches the gaps between characters. */
.bi .tr p { text-indent: 1em; text-align: left; } .bi .tr p.fn, .bi .tr p.capt, .bi .tr p.li { text-indent: 0; }
.bi .tr.pending::before { content: "…"; color: var(--muted); }
.bi .tr.failed::before { content: "（訳せませんでした）"; color: var(--muted); font-size: .85em; }
.bi .src p.li { padding-left: 1.2em; text-indent: -1.2em; }
.bi p.capt { color: var(--muted); font-size: .9em; }
"#;

const SCRIPT: &str = r#"
document.addEventListener('click', e => {
  const pm = e.target.closest('.pm');
  if (pm && window.ipc) { window.ipc.postMessage('page:' + pm.dataset.page); return; }
  const a = e.target.closest('a');
  if (!a) return;
  const h = a.getAttribute('href') || '';
  if (h.startsWith('#page-')) {
    const t = document.getElementById(h.slice(1));
    if (t) { e.preventDefault(); t.scrollIntoView({behavior: 'smooth', block: 'start', inline: 'start'}); }
  } else if (window.ipc && /^https?:|^mailto:/.test(h)) {
    e.preventDefault(); window.ipc.postMessage('open:' + h);
  }
});
if (document.body.classList.contains('vertical')) {
  // Vertical text scrolls right-to-left: map the wheel to horizontal movement.
  window.addEventListener('wheel', e => { if (!e.ctrlKey && Math.abs(e.deltaY) > Math.abs(e.deltaX)) { window.scrollBy(-e.deltaY, 0); e.preventDefault(); } }, {passive: false});
}
window.strataSetTheme = t => { const r = document.documentElement; r.classList.remove('light', 'dark'); if (t) r.classList.add(t); };
window.strataGotoPos = (p, y) => {
  let best = null;
  for (const el of document.querySelectorAll('[data-p="' + p + '"]')) { best = el; if (+el.dataset.y >= y - 4) break; }
  if (best) best.scrollIntoView({block: 'start', inline: 'start'}); else window.strataGotoPage(p);
};
window.strataGotoPage = p => { const t = document.getElementById('page-' + p); if (t) t.scrollIntoView({block: 'start', inline: 'start'}); };
"#;

pub fn to_html(doc: &ReflowDoc, o: &HtmlOptions) -> String {
    let ja = japanese(doc);
    let lang = if ja { "ja" } else { "en" };
    let root_class = match o.theme {
        Theme::Auto => "",
        Theme::Light => "light",
        Theme::Dark => "dark",
    };
    let mut h = String::new();
    // The translation column is horizontal, so vertical originals are shown horizontally too.
    let vertical = doc.vertical && o.bilingual.is_none();
    h.push_str(&format!(
        "<!doctype html>\n<html lang=\"{lang}\" class=\"{root_class}\">\n<head>\n<meta charset=\"utf-8\">\n<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n<meta name=\"generator\" content=\"StrataPDF\">\n<title>{}</title>\n<style>{CSS}{}</style>\n</head>\n<body class=\"{}\">\n<main{}>\n",
        esc_html(&doc.title),
        o.extra_css,
        if vertical { "vertical" } else { "" },
        if o.bilingual.is_some() { " class=\"bi-main\"" } else { "" }
    ));
    // The open list: `Some(true)` for a numbered one (`<ol>`).
    let mut list: Option<bool> = None;
    let spans_html = |s: &[Span]| spans_html_in(s, vertical);
    let close = |h: &mut String, list: &mut Option<bool>| {
        if let Some(numbered) = list.take() {
            h.push_str(if numbered { "</ol>\n" } else { "</ul>\n" });
        }
    };
    for (ni, n) in doc.nodes.iter().enumerate() {
        let a = doc.anchors.get(ni).map(|(p, y)| format!(" data-p=\"{}\" data-y=\"{:.0}\"", p + 1, y)).unwrap_or_default();
        if let Some(set) = o.bilingual
            && set.contains(&ni)
            && let Some(row) = bilingual_row(doc, ni, n, &a, o)
        {
            close(&mut h, &mut list);
            h.push_str(&row);
            continue;
        }
        if let Node::ListItem { spans } = n {
            if list.is_none() {
                match list_number(&plain(&strip_marker(spans))) {
                    Some((num, _)) => {
                        h.push_str(&format!("<ol start=\"{num}\">\n"));
                        list = Some(true);
                    }
                    None => {
                        h.push_str("<ul>\n");
                        list = Some(false);
                    }
                }
            }
        } else {
            close(&mut h, &mut list);
        }
        match n {
            Node::PageStart { page } => {
                let p = page + 1;
                if o.page_markers {
                    h.push_str(&format!("<span class=\"pm\" id=\"page-{p}\" data-page=\"{p}\" title=\"PDF の {p} ページを開く\">{p}</span>\n"));
                } else {
                    h.push_str(&format!("<span class=\"pm-anchor\" id=\"page-{p}\"></span>\n"));
                }
            }
            Node::Heading { level, spans } => h.push_str(&format!("<h{level}{a}>{}</h{level}>\n", spans_html(spans).trim())),
            Node::Paragraph { spans } => h.push_str(&format!("<p{a}>{}</p>\n", spans_html(spans).trim())),
            Node::ListItem { spans } => {
                let spans = strip_marker(spans);
                let mut spans = spans.as_slice();
                let mut first = None;
                // In a numbered list the number is the browser's.
                if list == Some(true)
                    && let Some((f, rest)) = spans.split_first()
                    && let Some((_, text)) = list_number(&f.text)
                {
                    first = Some(Span { text: text.to_string(), ..f.clone() });
                    spans = rest;
                }
                let head = first.as_ref().map(|f| spans_html(std::slice::from_ref(f))).unwrap_or_default();
                h.push_str(&format!("<li{a}>{}{}</li>\n", head, spans_html(spans).trim()));
            }
            Node::Figure { image, caption } => {
                let img = &doc.images[*image];
                h.push_str(&format!("<figure{a}><img src=\"{}\" width=\"{}\" alt=\"{}\" loading=\"lazy\">", esc_html(&(o.image_src)(img)), img.width, esc_html(&alt_text(caption, ""))));
                if !caption.is_empty() {
                    h.push_str(&format!("<figcaption>{}</figcaption>", spans_html(caption)));
                }
                h.push_str("</figure>\n");
            }
            Node::Table { image, caption, rows } => {
                let img = &doc.images[*image];
                h.push_str(&format!("<figure class=\"table\"><figcaption>{}</figcaption><img src=\"{}\" width=\"{}\" alt=\"{}\" loading=\"lazy\">", spans_html(caption), esc_html(&(o.image_src)(img)), img.width, esc_html(&alt_text(caption, ""))));
                if let Some(cells) = table_cells(rows) {
                    h.push_str(&format!("<details><summary>{}</summary><table>", table_text_label(ja)));
                    for (i, r) in cells.iter().enumerate() {
                        h.push_str("<tr>");
                        for c in r {
                            let tag = if i == 0 { "th" } else { "td" };
                            h.push_str(&format!("<{tag}>{}</{tag}>", esc_html(c)));
                        }
                        h.push_str("</tr>");
                    }
                    h.push_str("</table></details>");
                } else if !rows.is_empty() {
                    h.push_str(&format!("<details><summary>{}</summary><pre>", table_text_label(ja)));
                    h.push_str(&esc_html(&rows.iter().map(|r| fallback_row(r)).collect::<Vec<_>>().join("\n")));
                    h.push_str("</pre></details>");
                }
                h.push_str("</figure>\n");
            }
            Node::Footnote { spans } => h.push_str(&format!("<p class=\"fn\">{}</p>\n", spans_html(spans).trim())),
            Node::Html { html, .. } => h.push_str(&format!("<div class=\"md\"{a}>{}</div>\n", with_images(html, doc, o))),
            Node::PageImage { image, reason } => {
                let img = &doc.images[*image];
                h.push_str(&format!(
                    "<figure class=\"pageimg\"><div class=\"note\">{}</div><img src=\"{}\" width=\"{}\" alt=\"\" loading=\"lazy\"></figure>\n",
                    esc_html(&page_note(reason, ja)),
                    esc_html(&(o.image_src)(img)),
                    img.width
                ));
            }
            Node::Formula { image, text, latex, number } => {
                let img = &doc.images[*image];
                let num = number.as_ref().map(|n| format!("<span class=\"eqno\">({})</span>", esc_html(n))).unwrap_or_default();
                match latex.as_ref().and_then(|l| latex_to_mathml(l).map(|m| (l, m))) {
                    Some((l, m)) => h.push_str(&format!(
                        "<div class=\"formula\" data-latex=\"{}\" title=\"LaTeX: {}\">{m}{num}</div>\n",
                        esc_html(l),
                        esc_html(l)
                    )),
                    None => h.push_str(&format!("<div class=\"formula\"><img src=\"{}\" width=\"{}\" alt=\"{}\"></div>\n", esc_html(&(o.image_src)(img)), img.width * 2 / 3, esc_html(text))),
                }
            }
        }
    }
    close(&mut h, &mut list);
    h.push_str("</main>\n<script>");
    h.push_str(SCRIPT);
    h.push_str("</script>\n</body>\n</html>\n");
    h
}

/// `strata-img:N` in a Markdown block replaced by the image's address.
fn with_images(html: &str, doc: &ReflowDoc, o: &HtmlOptions) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(i) = rest.find("strata-img:") {
        out.push_str(&rest[..i]);
        let tail = &rest[i + "strata-img:".len()..];
        let digits = tail.bytes().take_while(u8::is_ascii_digit).count();
        match tail[..digits].parse::<usize>().ok().and_then(|n| doc.images.get(n)) {
            Some(img) => out.push_str(&esc_html(&(o.image_src)(img))),
            None => out.push_str(&rest[i..i + "strata-img:".len() + digits]),
        }
        rest = &tail[digits..];
    }
    out.push_str(rest);
    out
}

/// A side-by-side row: the original on the left, an empty translation cell on the right.
fn bilingual_row(doc: &ReflowDoc, ni: usize, n: &Node, a: &str, o: &HtmlOptions) -> Option<String> {
    let (full, src, tag) = match n {
        Node::Heading { level, spans } => (String::new(), format!("<h{level}>{}</h{level}>", spans_html(spans).trim()), format!("h{level}")),
        Node::Paragraph { spans } => (String::new(), format!("<p>{}</p>", spans_html(spans).trim()), "p".into()),
        Node::ListItem { spans } => (String::new(), format!("<p class=\"li\">• {}</p>", spans_html(&strip_marker(spans)).trim()), "p.li".into()),
        Node::Footnote { spans } => (String::new(), format!("<p class=\"fn\">{}</p>", spans_html(spans).trim()), "p.fn".into()),
        Node::Figure { image, caption } | Node::Table { image, caption, .. } if !caption.is_empty() => {
            let img = &doc.images[*image];
            let full = format!("<figure class=\"full\"><img src=\"{}\" width=\"{}\" alt=\"\" loading=\"lazy\"></figure>", esc_html(&(o.image_src)(img)), img.width);
            (full, format!("<p class=\"capt\">{}</p>", spans_html(caption).trim()), "p.capt".into())
        }
        _ => return None,
    };
    Some(format!("<div class=\"bi\"{a}>{full}<div class=\"src\">{src}</div><div class=\"tr pending\" id=\"tr-{ni}\" data-tag=\"{tag}\"></div></div>\n"))
}

/// LaTeX to MathML Core (rendered natively by Chromium/WebView2).
pub fn latex_to_mathml(latex: &str) -> Option<String> {
    mathml(latex, true)
}

/// LaTeX to MathML set in the line of text (Markdown `$...$`).
pub fn latex_to_mathml_inline(latex: &str) -> Option<String> {
    mathml(latex, false)
}

fn mathml(latex: &str, block: bool) -> Option<String> {
    use math_core::{LatexToMathML, MathCoreConfig, MathDisplay};
    thread_local! {
        static CONV: Option<LatexToMathML> = LatexToMathML::new(MathCoreConfig::default()).ok();
    }
    let display = if block { MathDisplay::Block } else { MathDisplay::Inline };
    CONV.with(|c| c.as_ref()?.convert_with_local_state(latex, display).ok().map(|r| r.mathml)).filter(|m| only_mathml(m))
}

/// Whether the converter's output holds nothing but MathML. math-core 0.8.2 copies the
/// text of `\operatorname{...}` into it unescaped, so "\operatorname{<script>}" would put a
/// live tag into the page; such a formula is shown as its source instead.
fn only_mathml(html: &str) -> bool {
    html.split('<').skip(1).all(|t| {
        let Some((tag, _)) = t.split_once('>') else { return false };
        let tag = tag.strip_prefix('/').unwrap_or(tag).trim_end_matches('/');
        let (name, attrs) = tag.split_once(char::is_whitespace).unwrap_or((tag, ""));
        // Every MathML element starts with "m" but these. ("marquee", "main", "map",
        // "mark", "menu" and "meta" are HTML.)
        let element = matches!(name, "semantics" | "annotation")
            || (name.starts_with('m') && name.bytes().all(|b| b.is_ascii_lowercase()) && !matches!(name, "marquee" | "main" | "map" | "mark" | "menu" | "meta"));
        let attrs = attrs.to_ascii_lowercase();
        // "\ref" links to a place in the page.
        if name == "a" {
            return attrs.is_empty() || attrs.strip_prefix("href=\"#").and_then(|a| a.strip_suffix('"')).is_some_and(|a| !a.contains('"'));
        }
        element && !attrs.split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '/')).any(|a| a.starts_with("on") || a.contains("href"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sp(text: &str, bold: bool, italic: bool) -> Span {
        Span { text: text.into(), style: super::super::Style { bold, italic, ..Default::default() }, link: None }
    }

    #[test]
    fn links_that_run_or_sign_in_are_dropped() {
        for l in ["https://example.com", "HTTP://example.com", "mailto:a@b.c", "other.md", "dir/a:b.md", "#page-3", "?q=a:b", "/top", ""] {
            assert!(link_allowed(l), "{l}");
        }
        for l in ["javascript:alert(1)", "JavaScript:alert(1)", " \u{1}javascript:alert(1)", "java\tscript:alert(1)", "java\nscript:alert(1)", "vbscript:x", "data:text/html,x", "file://server/share", "//server/share", "\\\\server\\share", "/\t/server/share", "/\\server", "C:\\x.exe"] {
            assert!(!link_allowed(l), "{l:?}");
            let s = Span { text: "x".into(), style: Default::default(), link: Some(l.into()) };
            assert_eq!(spans_html(&[s]), "x", "{l:?}");
        }
    }

    #[test]
    fn formulas_hold_only_mathml() {
        for l in [r"\operatorname{<script>}", r"\operatorname{<img src=x onerror=alert(1)>}", r"\operatorname{<mi onclick=alert(1)>}", r"\operatorname{<mi/onclick=alert(1)>}", r"\operatorname{<svg/onload=alert(1)>}", r"\operatorname*{<a href=x>}", r"\operatorname{</math>}<"] {
            for m in [latex_to_mathml(l), latex_to_mathml_inline(l)].into_iter().flatten() {
                assert!(!m.contains("<script") && !m.contains("<img") && !m.contains("<svg") && !m.contains("<a ") && !m.contains("onclick"), "{l}: {m}");
            }
        }
        for l in [r"a<b>c", r"\text{if <b> on href}", r"\operatorname{rank} A \leq \operatorname*{argmax}_x f", r"\begin{pmatrix}a & b\\ c & d\end{pmatrix}", r"\color{red}{x} \sqrt[3]{\frac{a}{b}} \overbrace{x}^{n}", r"\mathbf{x}\,\mathrm{km}"] {
            assert!(latex_to_mathml(l).is_some_and(|m| m.starts_with("<math")), "{l}");
        }
    }

    #[test]
    fn punctuation_stays_outside_emphasis() {
        assert_eq!(spans_md(&[sp("(E57", false, false), sp(",", false, true), sp(")", false, false)]), "(E57,)");
        assert_eq!(spans_md(&[sp("Name", true, false), sp(", Manon Bickert", true, false)]), "**Name, Manon Bickert**");
        assert_eq!(spans_md(&[sp("ridges", false, false), sp(". Journal of Geology", false, true), sp(" 84", false, false)]), "ridges. *Journal of Geology* 84");
    }

    #[test]
    fn emphasis_closes_next_to_cjk_punctuation() {
        // A marker between a letter and punctuation does not open or close.
        assert_eq!(spans_md(&[sp("変化によって", false, false), sp("，現在，", true, false), sp("海洋", false, false)]), "変化によって，**現在**，海洋");
        assert_eq!(spans_md(&[sp("語（注）", true, false), sp("続き", false, false)]), "**語（注**）続き");
        assert_eq!(spans_md(&[sp("本文", false, false), sp("「強調」", true, false), sp("本文", false, false)]), "本文「**強調**」本文");
        // Before a space the punctuation may stay inside.
        assert_eq!(spans_md(&[sp("Results.", true, false), sp(" We found", false, false)]), "**Results.** We found");
    }

    #[test]
    fn adjacent_emphasis_reads_as_written() {
        assert_eq!(spans_md(&[sp("Annu. Rep. Active Fault Pa", false, true), sp("leoearthquake Res.,", false, true), sp(" ", false, false), sp("7", true, false)]), "*Annu. Rep. Active Fault Paleoearthquake Res.,* **7**");
        assert_eq!(spans_md(&[sp("a", true, false), sp("b", false, true)]), "**a***b*");
        assert_eq!(spans_md(&[sp("a.", true, false), sp("b", false, true)]), "**a**.*b*");
        let mono = Span { text: "a****b".into(), style: super::super::Style { mono: true, ..Default::default() }, link: None };
        assert_eq!(spans_md(&[mono]), "`a****b`");
        // A link to a page of the PDF (not written) does not split the run.
        let mut three = sp("3", true, false);
        three.link = Some("#page-4".into());
        assert_eq!(spans_md(&[sp("(", false, false), three, sp("D", true, false), sp(")", false, false)]), "(**3D**)");
    }

    #[test]
    fn scripts_inside_emphasis() {
        let sub = Span { text: "2".into(), style: super::super::Style { italic: true, sub: true, ..Default::default() }, link: None };
        assert_eq!(spans_md(&[sp("H", false, true), sub.clone(), sp("O", false, true)]), "*H<sub>2</sub>O*");
        // A marker before a tag would follow a letter: the script stays outside.
        let sup = Span { text: "2".into(), style: super::super::Style { italic: true, sup: true, ..Default::default() }, link: None };
        assert_eq!(spans_md(&[sp("x", false, false), sup]), "x<sup>*2*</sup>");
        let bold_sub = Span { text: "Obs".into(), style: super::super::Style { bold: true, sub: true, ..Default::default() }, link: None };
        assert_eq!(spans_md(&[sp("d", true, true), bold_sub]), "***d***<sub>**Obs**</sub>");
    }

    #[test]
    fn line_starts_are_guarded() {
        assert_eq!(guard_line("# not a heading"), "\\# not a heading");
        assert_eq!(guard_line("1. not a list"), "1\\. not a list");
        assert_eq!(guard_line("1.5 km"), "1.5 km");
        assert_eq!(guard_line("1."), "1\\.");
        assert_eq!(guard_line("- not a list"), "\\- not a list");
        assert_eq!(guard_line("-15 °C"), "-15 °C");
        assert_eq!(guard_line("*Fig. 1.* caption"), "*Fig. 1.* caption");
        assert_eq!(guard_line("---"), "\\---");
    }

    #[test]
    fn tables_with_agreeing_rows_become_tables() {
        let rows: Vec<String> = ["Volcano\tDepth\tH2O", "A\t430\t1.2", "B\t1210\t3.5", "note on the table"].iter().map(|s| s.to_string()).collect();
        let t = md_table(&rows).unwrap();
        assert!(t.starts_with("| Volcano | Depth | H2O |\n| --- | --- | --- |\n| A | 430 | 1.2 |\n"));
        assert!(t.contains("| note on the table |  |  |\n"));
        assert!(md_table(&["a\tb".to_string(), "c".to_string(), "d".to_string()]).is_none());
    }

    #[test]
    fn wide_grids_become_tables() {
        // 16 columns, every row with all of them (empty cells kept): a grid of the
        // table's own columns.
        let row = |first: &str, v: &str| std::iter::once(first.to_string()).chain((1..16).map(|k| format!("{v}{k}"))).collect::<Vec<_>>().join("\t");
        let mut rows = vec![row("Sample", "E"), row("S1", "0."), row("S2", "1.")];
        rows.push(["(ppm)"].into_iter().chain([""; 15]).collect::<Vec<_>>().join("\t"));
        let t = md_table(&rows).unwrap();
        assert!(t.starts_with("| Sample | E1 | E2 |"), "{t}");
        assert!(t.contains("| (ppm) |  |"));
        // Rows of lines side by side that mostly agree on so many columns: no table.
        rows.push("note\tline".to_string());
        assert!(md_table(&rows).is_none());
    }

    #[test]
    fn rows_shown_as_text_keep_no_empty_cells_at_the_end() {
        assert_eq!(fallback_row("n\t5\t\t1\t\t"), "n | 5 |  | 1");
        assert_eq!(fallback_row("(ppm)\t\t\t"), "(ppm)");
        assert_eq!(fallback_row("\tB\tC"), " | B | C");
    }

    #[test]
    fn list_numbers_are_read() {
        assert_eq!(list_number("3. Internal velocity"), Some(("3".into(), "Internal velocity")));
        assert_eq!(list_number("(12) item"), Some(("12".into(), "item")));
        assert_eq!(list_number("1.5 km"), None);
        assert_eq!(list_number("item"), None);
    }

    #[test]
    fn escapes_are_sparse() {
        assert_eq!(esc_md("Mg# of 49 and <2 kbar [3]"), "Mg# of 49 and <2 kbar [3]");
        assert_eq!(esc_md("<b>x</b> a_b *c*"), "\\<b>x\\</b> a\\_b \\*c\\*");
        assert_eq!(esc_md("~10 km and ~20 km"), "\\~10 km and \\~20 km");
        assert_eq!(esc_md("costs $5 and $10"), "costs \\$5 and \\$10");
        // "](" across two spans of other emphasis is no link either.
        assert_eq!(spans_md(&[sp("see [Note]", false, true), sp("(text)", false, false)]), "*see \\[Note\\]*(text)");
        assert_eq!(spans_md(&[sp("[Note]", false, false), sp("(text)", true, false)]), "\\[Note\\]**(text)**");
        assert_eq!(spans_md(&[sp("[3]", false, false), sp(" and (4)", true, false)]), "[3] **and (4)**");
    }

    #[test]
    fn formulas_and_table_labels() {
        let formula = |latex: &str, number: Option<&str>| ReflowDoc {
            nodes: vec![Node::Formula { image: 0, text: String::new(), latex: Some(latex.into()), number: number.map(String::from) }],
            images: vec![ReflowImage { id: "f.png".into(), page: 0, bbox: Default::default(), width: 1, height: 1, png: Vec::new() }],
            ..Default::default()
        };
        let md = |d: &ReflowDoc| to_markdown(d, &|im| im.id.clone());
        assert_eq!(md(&formula("x=1", Some("2"))), "$$\nx=1 \\tag{2}\n$$\n\n");
        assert_eq!(md(&formula("x=1 \\tag{2}", Some("2"))), "$$\nx=1 \\tag{2}\n$$\n\n");
        let table = |text: &str| ReflowDoc {
            nodes: vec![
                Node::Paragraph { spans: vec![sp(text, false, false)] },
                Node::Table { image: 0, caption: Vec::new(), rows: vec!["one line".into(), "a\tb\tc".into()] },
            ],
            images: vec![ReflowImage { id: "t.png".into(), page: 0, bbox: Default::default(), width: 1, height: 1, png: Vec::new() }],
            ..Default::default()
        };
        assert!(md(&table("English text")).contains("<summary>Table text</summary>"));
        assert!(md(&table("日本語のテキスト")).contains("<summary>表のテキスト</summary>"));
    }

    #[test]
    fn image_links_survive_parentheses_and_spaces() {
        assert_eq!(image_link("Deplus 1995 - Krakatau (Indonesia)_files", "p1_1.png"), "Deplus%201995%20-%20Krakatau%20%28Indonesia%29_files/p1_1.png");
        assert_eq!(image_link("浅間火山_files", "p2_3.png"), "浅間火山_files/p2_3.png");
        assert_eq!(image_link("a#b%c_files", "x.png"), "a%23b%25c_files/x.png");
    }
}
