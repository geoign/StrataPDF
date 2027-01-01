//! Markdown and plain-text files in the text view.
//!
//! The file is decoded (UTF-8, UTF-16 with BOM, or Shift_JIS), shown as plain
//! text in the page view (MuPDF lays it out) and turned into the reflow model
//! directly for the text view: headings and paragraphs become ordinary nodes, so
//! fonts, translation and export work on them; lists, code, tables, quotes and
//! paragraphs with images become HTML blocks.

use std::ops::Range;
use std::path::{Path, PathBuf};

use pulldown_cmark::{CowStr, Event, Options, Parser, Tag, TagEnd};

use super::output::{browser_url, latex_to_mathml, latex_to_mathml_inline, link_allowed, url_scheme};
use super::{Node, ReflowDoc, ReflowImage, Span, Style};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarkupKind {
    Markdown,
    Text,
}

/// Markdown or plain text, by file extension.
pub fn kind_of(path: &Path) -> Option<MarkupKind> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "md" | "markdown" | "mdown" | "mkd" | "mkdn" => Some(MarkupKind::Markdown),
        "txt" | "text" => Some(MarkupKind::Text),
        _ => None,
    }
}

/// Text of a file: UTF-8 or UTF-16 by BOM, UTF-8, else Shift_JIS (Windows-31J).
pub fn decode(bytes: &[u8]) -> String {
    let s = if let Some((enc, bom)) = encoding_rs::Encoding::for_bom(bytes) {
        enc.decode_without_bom_handling(&bytes[bom..]).0.into_owned()
    } else if let Ok(s) = std::str::from_utf8(bytes) {
        s.to_owned()
    } else {
        encoding_rs::SHIFT_JIS.decode(bytes).0.into_owned()
    };
    s.replace("\r\n", "\n").replace('\r', "\n")
}

pub fn read(path: &Path) -> std::io::Result<String> {
    Ok(decode(&std::fs::read(path)?))
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32, 0x3000..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0xFF00..=0xFFEF)
}

/// The reflow model of a Markdown or text file. `pages`: page count of the page
/// view, to place each block approximately for switching views.
pub fn build(path: &Path, text: &str, kind: MarkupKind, pages: usize) -> ReflowDoc {
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let mut b = Builder { doc: ReflowDoc::default(), len: text.len().max(1), pages: pages.max(1) as u32 };
    match kind {
        MarkupKind::Markdown => b.markdown(text, path.parent().unwrap_or(Path::new("."))),
        MarkupKind::Text => b.text(text),
    }
    let mut doc = b.doc;
    doc.title = doc
        .nodes
        .iter()
        .find_map(|n| match n {
            Node::Heading { spans, .. } => Some(spans.iter().map(|s| s.text.as_str()).collect::<String>()),
            _ => None,
        })
        .unwrap_or(stem);
    doc
}

struct Builder {
    doc: ReflowDoc,
    len: usize,
    pages: u32,
}

enum ImageLoad {
    Loaded(usize),
    Passthrough,
    Rejected,
}

#[derive(Debug, PartialEq, Eq)]
enum LocalImagePath {
    Safe(PathBuf),
    Passthrough,
    Rejected,
}

impl Builder {
    fn push(&mut self, n: Node, at: usize) {
        // The page view shows the same text: place the block by its offset.
        let page = ((at as f64 / self.len as f64) * self.pages as f64) as u32;
        self.doc.nodes.push(n);
        self.doc.anchors.push((page.min(self.pages - 1), 0.0));
    }

    /// Blank lines separate paragraphs. Japanese text keeps one paragraph per line
    /// (novels and notes are written that way); other text joins wrapped lines.
    fn text(&mut self, text: &str) {
        let cjk = text.chars().filter(|&c| is_cjk(c)).count();
        let per_line = cjk * 5 > text.chars().filter(|c| !c.is_whitespace()).count();
        let mut at = 0;
        for block in text.split("\n\n") {
            let start = at;
            at += block.len() + 2;
            let mut off = start;
            if per_line {
                for line in block.split('\n') {
                    let line_at = off;
                    off += line.len() + 1;
                    if !line.trim().is_empty() {
                        // The style sheet indents Japanese paragraphs itself.
                        self.push(Node::Paragraph { spans: vec![plain_span(line.trim_end().trim_start_matches('\u{3000}'))] }, line_at);
                    }
                }
            } else {
                let joined = block.split('\n').map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ");
                if !joined.is_empty() {
                    self.push(Node::Paragraph { spans: vec![plain_span(&joined)] }, start);
                }
            }
        }
    }

    fn markdown(&mut self, text: &str, dir: &Path) {
        let opts = Options::ENABLE_TABLES
            | Options::ENABLE_STRIKETHROUGH
            | Options::ENABLE_TASKLISTS
            | Options::ENABLE_FOOTNOTES
            | Options::ENABLE_MATH
            | Options::ENABLE_YAML_STYLE_METADATA_BLOCKS;
        let events: Vec<(Event, Range<usize>)> = Parser::new_ext(text, opts).into_offset_iter().collect();
        let mut i = 0;
        while i < events.len() {
            let (ev, range) = &events[i];
            match ev {
                Event::Start(tag) => {
                    let end = matching_end(&events, i);
                    let inner = &events[i + 1..end];
                    let source = text[range.clone()].to_string();
                    match tag {
                        Tag::MetadataBlock(_) => {}
                        Tag::Heading { level, .. } => self.push(Node::Heading { level: *level as u8, spans: inline(inner) }, range.start),
                        Tag::Paragraph if !inner.iter().any(|(e, _)| matches!(e, Event::Start(Tag::Image { .. }) | Event::DisplayMath(_))) => {
                            self.push(Node::Paragraph { spans: inline(inner) }, range.start)
                        }
                        _ => {
                            let html = self.html(&events[i..=end], dir);
                            self.push(Node::Html { html, md: source }, range.start);
                        }
                    }
                    i = end + 1;
                }
                Event::Rule => {
                    self.push(Node::Html { html: "<hr>".into(), md: "---".into() }, range.start);
                    i += 1;
                }
                Event::Html(h) | Event::InlineHtml(h) => {
                    self.push(Node::Html { html: safe_html(h), md: h.to_string() }, range.start);
                    i += 1;
                }
                _ => i += 1,
            }
        }
    }

    /// HTML of a block. Local images become document images (`strata-img:N`,
    /// resolved when the page is written); formulas become MathML; raw HTML and links
    /// keep only what is harmless (`safe_html`, `link_allowed`).
    fn html(&mut self, events: &[(Event, Range<usize>)], dir: &Path) -> String {
        let mut out = Vec::with_capacity(events.len());
        // The lines of a block of raw HTML, which are events of their own.
        let mut raw = String::new();
        let mut link_dropped = false;
        for (e, _) in events {
            if let Event::Html(t) = e {
                raw.push_str(t);
                continue;
            }
            if !raw.is_empty() {
                out.push(Event::Html(safe_html(&std::mem::take(&mut raw)).into()));
            }
            out.push(match e {
                // (Links do not nest in Markdown.)
                Event::Start(Tag::Link { dest_url, .. }) if !link_allowed(dest_url) => {
                    link_dropped = true;
                    continue;
                }
                Event::End(TagEnd::Link) if std::mem::take(&mut link_dropped) => continue,
                Event::Start(Tag::Image { link_type, dest_url, title, id }) => {
                    let dest = match self.image(dir, dest_url) {
                        ImageLoad::Loaded(n) => CowStr::from(format!("strata-img:{n}")),
                        ImageLoad::Passthrough => dest_url.clone(),
                        ImageLoad::Rejected => CowStr::from(""),
                    };
                    Event::Start(Tag::Image { link_type: *link_type, dest_url: dest, title: title.clone(), id: id.clone() })
                }
                Event::InlineHtml(t) => Event::InlineHtml(safe_html(t).into()),
                Event::InlineMath(t) => Event::InlineHtml(math_html(t, false).into()),
                Event::DisplayMath(t) => Event::InlineHtml(math_html(t, true).into()),
                e => e.clone(),
            });
        }
        let mut s = String::new();
        pulldown_cmark::html::push_html(&mut s, out.into_iter());
        s
    }

    /// Load a local image next to the file. URLs and unreadable files remain as
    /// written; unsafe local paths are removed from the generated HTML.
    fn image(&mut self, dir: &Path, url: &str) -> ImageLoad {
        let path = match local_image_path(dir, url) {
            LocalImagePath::Safe(path) => path,
            LocalImagePath::Passthrough => return ImageLoad::Passthrough,
            LocalImagePath::Rejected => return ImageLoad::Rejected,
        };
        let data = match std::fs::read(&path) {
            Ok(data) => data,
            Err(_) => return ImageLoad::Passthrough,
        };
        let img = match image::load_from_memory(&data) {
            Ok(img) => img,
            Err(_) => return ImageLoad::Passthrough,
        };
        let png = if data.starts_with(b"\x89PNG") {
            data
        } else {
            let mut v = Vec::new();
            if img.write_to(&mut std::io::Cursor::new(&mut v), image::ImageFormat::Png).is_err() {
                return ImageLoad::Passthrough;
            }
            v
        };
        let n = self.doc.images.len();
        self.doc.images.push(ReflowImage { id: format!("md{n}.png"), page: 0, bbox: Default::default(), width: img.width(), height: img.height(), png });
        ImageLoad::Loaded(n)
    }
}

/// Resolve an untrusted Markdown image destination without allowing it to leave the
/// document's folder (the repository, for a document in one: reports often keep their
/// figures in "../figures") or to name a Windows network or device path.
fn local_image_path(dir: &Path, url: &str) -> LocalImagePath {
    let url = browser_url(url);
    match url_scheme(&url).as_deref() {
        Some("http" | "https" | "data") => return LocalImagePath::Passthrough,
        // "file:" among them: exported HTML would fetch "file://server/share".
        Some(_) => return LocalImagePath::Rejected,
        None if url.starts_with('#') => return LocalImagePath::Passthrough,
        None => {}
    }
    let Some(rel) = percent_decode_path(url.split(['#', '?']).next().unwrap_or(&url)) else {
        return LocalImagePath::Rejected;
    };
    // (":" names a drive or a stream of a file.)
    if rel.is_empty() || rel.starts_with(['/', '\\']) || rel.contains(['\0', ':']) {
        return LocalImagePath::Rejected;
    }
    let Some(base) = full_path(dir) else {
        return LocalImagePath::Passthrough;
    };
    let root = base.ancestors().find(|d| d.join(".git").exists()).unwrap_or(&base);
    let mut path = base.clone();
    for part in rel.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => {
                path.pop();
            }
            part => path.push(part),
        }
    }
    if path == root || !path.starts_with(root) {
        return LocalImagePath::Rejected;
    }
    // A link or junction on the way may lead anywhere. It is not followed even to look:
    // opening one that points to a server would already sign in there.
    if path.ancestors().take_while(|p| *p != root).any(|p| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink())) {
        return LocalImagePath::Rejected;
    }
    LocalImagePath::Safe(path)
}

/// The full path of the document's folder, as a verbatim path on Windows: names like "NUL"
/// below it are then files, not devices.
fn full_path(dir: &Path) -> Option<PathBuf> {
    // (The folder of "x.md" is "".)
    let dir = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
    if let Ok(p) = std::fs::canonicalize(dir) {
        return Some(p);
    }
    // Some volumes (RAM disks, rclone mounts) cannot tell the final path of a folder.
    let p = std::path::absolute(dir).ok().filter(|p| p.is_dir())?;
    if !cfg!(windows) {
        return Some(p);
    }
    let s = p.to_str()?;
    Some(match s.strip_prefix(r"\\") {
        Some(rest) if rest.starts_with(['?', '.']) => p,
        Some(rest) => PathBuf::from(format!(r"\\?\UNC\{rest}")),
        None => PathBuf::from(format!(r"\\?\{s}")),
    })
}

fn percent_decode_path(path: &str) -> Option<String> {
    let bytes = path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(high), Some(low)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            decoded.push((high << 4) | low);
            i += 3;
            continue;
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(decoded).ok()
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// A tag of raw HTML in a Markdown file that may be shown, or a comment.
enum RawTag {
    Comment,
    /// Elements that only format text; `keep`: written to the HTML (without attributes).
    Known { name: String, open: bool, keep: bool },
}

/// The tag or comment that `s` begins with, and its length. `None` for anything else, and
/// for elements that run, load or style something.
fn raw_tag(s: &str) -> Option<(RawTag, usize)> {
    if let Some(rest) = s.strip_prefix("<!--") {
        return rest.find("-->").map(|n| (RawTag::Comment, "<!--".len() + n + "-->".len()));
    }
    let rest = s.strip_prefix('<')?;
    let (open, rest) = rest.strip_prefix('/').map_or((true, rest), |r| (false, r));
    let n = rest.bytes().take_while(u8::is_ascii_alphanumeric).count();
    if !rest[n..].starts_with(|c: char| c == '>' || c == '/' || c.is_ascii_whitespace()) {
        return None;
    }
    let name = rest[..n].to_ascii_lowercase();
    let keep = match name.as_str() {
        "b" | "blockquote" | "br" | "code" | "dd" | "del" | "details" | "dl" | "dt" | "em" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "hr" | "i" | "ins" | "kbd" | "li" | "mark" | "ol" | "p" | "pre"
        | "s" | "small" | "strong" | "sub" | "summary" | "sup" | "table" | "tbody" | "td" | "tfoot" | "th" | "thead" | "tr" | "u" | "ul" => true,
        "a" | "center" | "div" | "font" | "span" => false,
        _ => return None,
    };
    // The end of the tag: a ">" outside the quotes of its attributes.
    let mut quote = None;
    for (i, c) in rest.char_indices().skip(n) {
        match (quote, c) {
            (None, '>') => return Some((RawTag::Known { name, open, keep }, s.len() - rest.len() + i + 1)),
            (None, '"' | '\'') => quote = Some(c),
            (Some(q), c) if c == q => quote = None,
            _ => {}
        }
    }
    None
}

/// Raw HTML of a Markdown file for the page. The file is untrusted and a script in the page
/// could talk to the program, so the only tags written are those of [`raw_tag`], without
/// their attributes; comments stay hidden and everything else is shown as text.
fn safe_html(raw: &str) -> String {
    let mut o = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(c) = rest.chars().next() {
        let mut len = c.len_utf8();
        match c {
            '<' => match raw_tag(rest) {
                Some((tag, n)) => {
                    len = n;
                    if let RawTag::Known { name, open, keep: true } = tag {
                        o.push_str(&format!("<{}{name}>", if open { "" } else { "/" }));
                    }
                }
                None => o.push_str("&lt;"),
            },
            '>' => o.push_str("&gt;"),
            // ("&" as it is: character references are text whatever they stand for.)
            c => o.push(c),
        }
        rest = &rest[len..];
    }
    o
}

fn math_html(latex: &str, display: bool) -> String {
    let m = if display { latex_to_mathml(latex) } else { latex_to_mathml_inline(latex) };
    match m {
        Some(m) if display => format!("<div class=\"formula\">{m}</div>"),
        Some(m) => m,
        None => format!("<code>{}</code>", latex.replace('&', "&amp;").replace('<', "&lt;")),
    }
}

/// Index of the `End` that closes the `Start` at `i`.
fn matching_end(events: &[(Event, Range<usize>)], i: usize) -> usize {
    let mut depth = 0;
    for (k, (e, _)) in events.iter().enumerate().skip(i) {
        match e {
            Event::Start(_) => depth += 1,
            Event::End(_) => {
                depth -= 1;
                if depth == 0 {
                    return k;
                }
            }
            _ => {}
        }
    }
    events.len() - 1
}

fn plain_span(t: &str) -> Span {
    Span { text: t.to_string(), style: Style::default(), link: None }
}

/// Spans of a heading's or paragraph's inline content.
fn inline(events: &[(Event, Range<usize>)]) -> Vec<Span> {
    let mut spans: Vec<Span> = Vec::new();
    let (mut bold, mut italic, mut sup, mut sub) = (0, 0, 0, 0);
    let mut links: Vec<String> = Vec::new();
    // A line break inside a paragraph: a space, except next to Japanese.
    let mut pending_break = false;
    for (e, _) in events {
        let (text, mono, math, is_sup) = match e {
            Event::Text(t) => (t.to_string(), false, false, false),
            Event::Code(t) => (t.to_string(), true, false, false),
            Event::Html(t) | Event::InlineHtml(t) => {
                match raw_tag(t) {
                    Some((RawTag::Known { name, open, .. }, _)) => {
                        let count = match name.as_str() {
                            "b" | "strong" => &mut bold,
                            "i" | "em" => &mut italic,
                            "sup" => &mut sup,
                            "sub" => &mut sub,
                            name => {
                                pending_break |= name == "br";
                                continue;
                            }
                        };
                        *count = if open { *count + 1 } else { (*count - 1).max(0) };
                        continue;
                    }
                    Some((RawTag::Comment, _)) => continue,
                    // Shown as it is written.
                    None => (t.to_string(), false, false, false),
                }
            }
            Event::InlineMath(t) | Event::DisplayMath(t) => (t.to_string(), false, true, false),
            Event::FootnoteReference(l) => (format!("[{l}]"), false, false, true),
            Event::SoftBreak | Event::HardBreak => {
                pending_break = true;
                continue;
            }
            Event::Start(t) => {
                match t {
                    Tag::Strong => bold += 1,
                    Tag::Emphasis => italic += 1,
                    Tag::Superscript => sup += 1,
                    Tag::Subscript => sub += 1,
                    Tag::Link { dest_url, .. } => links.push(dest_url.to_string()),
                    _ => {}
                }
                continue;
            }
            Event::End(t) => {
                match t {
                    TagEnd::Strong => bold -= 1,
                    TagEnd::Emphasis => italic -= 1,
                    TagEnd::Superscript => sup -= 1,
                    TagEnd::Subscript => sub -= 1,
                    TagEnd::Link => {
                        links.pop();
                    }
                    _ => {}
                }
                continue;
            }
            _ => continue,
        };
        if text.is_empty() {
            continue;
        }
        let style = Style { bold: bold > 0, italic: italic > 0, sup: sup > 0 || is_sup, sub: sub > 0, mono, math };
        let link = links.last().cloned();
        if std::mem::take(&mut pending_break) {
            let prev = spans.last().and_then(|s| s.text.chars().last());
            let next = text.chars().next();
            if !prev.is_some_and(is_cjk) && !next.is_some_and(is_cjk) {
                push_text(&mut spans, " ", Style { math: false, ..style }, link.clone());
            }
        }
        push_text(&mut spans, &text, style, link);
    }
    spans
}

fn push_text(spans: &mut Vec<Span>, text: &str, style: Style, link: Option<String>) {
    match spans.last_mut() {
        Some(s) if s.style == style && s.link == link && !style.math => s.text.push_str(text),
        _ => spans.push(Span { text: text.to_string(), style, link }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn md(s: &str) -> ReflowDoc {
        build(Path::new("x.md"), s, MarkupKind::Markdown, 3)
    }

    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("strata-markup-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn headings_and_paragraphs_are_nodes() {
        let d = md("# Title\n\nSome **bold** and `code`,\nwrapped line.\n\n日本語の\n段落。\n");
        assert_eq!(d.title, "Title");
        assert!(matches!(&d.nodes[0], Node::Heading { level: 1, .. }));
        let Node::Paragraph { spans } = &d.nodes[1] else { panic!() };
        let t: String = spans.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(t, "Some bold and code, wrapped line.");
        assert!(spans.iter().any(|s| s.style.bold && s.text == "bold"));
        assert!(spans.iter().any(|s| s.style.mono && s.text == "code"));
        let Node::Paragraph { spans } = &d.nodes[2] else { panic!() };
        assert_eq!(spans[0].text, "日本語の段落。");
    }

    #[test]
    fn blocks_become_html() {
        let d = md("- a\n- b\n\n```rust\nfn x() {}\n```\n\n| A | B |\n|---|---|\n| 1 | 2 |\n\n> quote\n");
        let html: Vec<&str> = d.nodes.iter().filter_map(|n| if let Node::Html { html, .. } = n { Some(html.as_str()) } else { None }).collect();
        assert_eq!(html.len(), 4);
        assert!(html[0].contains("<li>a</li>"));
        assert!(html[1].contains("<code class=\"language-rust\">"));
        assert!(html[2].contains("<table>"));
        assert!(html[3].contains("<blockquote>"));
        let Node::Html { md, .. } = &d.nodes[0] else { panic!() };
        assert_eq!(md.trim(), "- a\n- b");
    }

    #[test]
    fn raw_html_is_inert_in_every_markdown_context() {
        let d = md(
            "<script>window.ipc.postMessage('key:ctrl+w')</script>\n\n\
             Text <img src=x onerror=alert(1)> tail.\n\n\
             - **safe** [docs](https://example.com) <iframe src=https://example.com></iframe>\n",
        );
        let image_src = |im: &ReflowImage| im.id.clone();
        let rendered = super::super::output::to_html(
            &d,
            &super::super::output::HtmlOptions {
                theme: super::super::output::Theme::Auto,
                page_markers: false,
                image_src: &image_src,
                extra_css: "",
                bilingual: None,
            },
        );

        assert!(rendered.contains("&lt;script&gt;window.ipc.postMessage('key:ctrl+w')&lt;/script&gt;"));
        assert!(!rendered.contains("<script>window.ipc.postMessage('key:ctrl+w')</script>"));
        assert!(rendered.contains("&lt;img src=x onerror=alert(1)&gt;"));
        assert!(!rendered.contains("<img src=x onerror=alert(1)>"));
        assert!(rendered.contains("&lt;iframe src=https://example.com&gt;&lt;/iframe&gt;"));
        assert!(rendered.contains("<strong>safe</strong>"));
        assert!(rendered.contains("<a href=\"https://example.com\">docs</a>"));
    }

    #[test]
    fn harmless_raw_html_still_formats() {
        // As StrataPDF writes Markdown itself: page comments, scripts, notes, table text.
        assert_eq!(safe_html("<!-- page 1 -->\n"), "\n");
        assert_eq!(safe_html("<!-- a\nb --><details open><summary>T &amp; U</summary>"), "<details><summary>T &amp; U</summary>");
        assert_eq!(safe_html("<P ALIGN='a>b' onclick=\"x\">c</P><br/>"), "<p>c</p><br>");
        assert_eq!(safe_html("<div><a href=\"javascript:x\">t</a></div>"), "t");
        for raw in ["<script>", "</script >", "<style>", "<svg/onload=x>", "<math>", "<textarea>", "<p", "<p title=\"", "<!-- open", "<pré>", "<b\u{0}>", "<?x?>", "<!doctype>"] {
            assert!(!safe_html(raw).contains(['<', '>']), "{raw}");
        }

        let d = md("H<sub>2</sub>O, x<sup>2</sup><!-- c --> and <b>bold</b><br>line</sup>.\n");
        let Node::Paragraph { spans } = &d.nodes[0] else { panic!() };
        assert_eq!(super::super::output::spans_html(spans), "H<sub>2</sub>O, x<sup>2</sup> and <strong>bold</strong> line.");
    }

    #[test]
    fn links_in_blocks_are_checked() {
        let d = md("- [a](javascript:alert(1)) [b](https://example.com) [c](<java&Tab;script:x>) [d](other.md)\n");
        let Node::Html { html, .. } = &d.nodes[0] else { panic!() };
        assert!(html.contains("<li>a <a href=\"https://example.com\">b</a> c <a href=\"other.md\">d</a></li>"), "{html}");
    }

    #[test]
    fn math_and_links() {
        let d = md("Energy $E=mc^2$ in [docs](https://example.com).\n\n$$\nx^2\n$$\n");
        let Node::Paragraph { spans } = &d.nodes[0] else { panic!() };
        assert!(spans.iter().any(|s| s.style.math && s.text == "E=mc^2"));
        assert!(spans.iter().any(|s| s.link.as_deref() == Some("https://example.com")));
        let Node::Html { html, .. } = &d.nodes[1] else { panic!() };
        assert!(html.contains("<math"));
    }

    #[test]
    fn unsafe_image_paths_are_rejected() {
        let dir = test_dir("unsafe-image");
        for url in [
            "//server/share/x.png",
            r"\\server\share\x.png",
            r"\\?\C:\secret.png",
            "/secret.png",
            r"\secret.png",
            "../secret.png",
            r"..\secret.png",
            "images/../../secret.png",
            "C:secret.png",
            "C:/secret.png",
            r"C:\secret.png",
            "%2E%2E/secret.png",
            "%2F%2Fserver/share/x.png",
            "%5C%5Cserver%5Cshare%5Cx.png",
            "file://server/share/x.png",
            "FILE:///C:/secret.png",
            "\t//server/share/x.png",
            "//server/share/a://b.png",
            "x.png:stream",
            "images/..",
        ] {
            assert_eq!(local_image_path(&dir, url), LocalImagePath::Rejected, "{url}");
        }
        assert_eq!(local_image_path(&dir, "https://example.com/x.png"), LocalImagePath::Passthrough);
        assert_eq!(local_image_path(&dir, "DATA:image/png;base64,eA=="), LocalImagePath::Passthrough);
        assert_eq!(percent_decode_path("images/100%.png").as_deref(), Some("images/100%.png"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn documents_of_a_repository_share_its_images() {
        let root = test_dir("repository-image");
        let dir = root.join("project").join("reports");
        std::fs::create_dir_all(&dir).unwrap();
        let safe = |url: &str| matches!(local_image_path(&dir, url), LocalImagePath::Safe(_));
        assert!(!safe("../figures/a.png"));
        std::fs::create_dir_all(root.join("project/.git")).unwrap();
        assert!(safe("../figures/a.png"));
        assert!(safe("../figures/../figures/a.png"));
        assert!(!safe("../../a.png"));
        assert!(!safe("../../projects/a.png"));
        assert!(!safe(".."));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_document_without_a_folder_is_in_the_current_one() {
        assert!(matches!(local_image_path(Path::new(""), "a.png"), LocalImagePath::Safe(_)));
    }

    #[test]
    fn rejected_image_paths_are_inert() {
        let d = md("![probe](//attacker.example/share/probe.png)");
        assert!(d.images.is_empty());
        let Node::Html { html, .. } = &d.nodes[0] else { panic!() };
        assert!(html.contains("src=\"\""));
        assert!(!html.contains("attacker.example"));
    }

    #[test]
    fn relative_image_paths_still_load() {
        let dir = test_dir("relative-image");
        let images = dir.join("images");
        std::fs::create_dir_all(&images).unwrap();
        let mut png = Vec::new();
        image::DynamicImage::new_rgba8(1, 1).write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).unwrap();
        std::fs::write(images.join("pixel one.png"), png).unwrap();

        let d = build(&dir.join("document.md"), "![local](images/pixel%20one.png)", MarkupKind::Markdown, 1);
        assert_eq!(d.images.len(), 1);
        let Node::Html { html, .. } = &d.nodes[0] else { panic!() };
        assert!(html.contains("src=\"strata-img:0\""));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn linked_folders_are_not_followed() {
        let root = test_dir("linked-image");
        let (dir, outside) = (root.join("document"), root.join("outside"));
        for d in [&dir, &outside] {
            std::fs::create_dir_all(d).unwrap();
        }
        let link = dir.join("link");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        // (A junction, which needs no rights, unlike a symbolic link.)
        #[cfg(windows)]
        assert!(std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&link).arg(&outside).output().unwrap().status.success());

        assert!(link.exists());
        assert_eq!(local_image_path(&dir, "link/x.png"), LocalImagePath::Rejected);
        assert!(matches!(local_image_path(&dir, "other/x.png"), LocalImagePath::Safe(_)));
        // (The link itself goes first: nothing behind it is to be deleted.)
        let _ = std::fs::remove_dir(&link).or_else(|_| std::fs::remove_file(&link));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn front_matter_is_skipped_and_anchors_spread_over_pages() {
        let d = md("---\ntitle: x\n---\n\n# A\n\ntext\n\n# B\n\nmore text at the end\n");
        assert!(matches!(&d.nodes[0], Node::Heading { .. }));
        assert_eq!(d.anchors.len(), d.nodes.len());
        assert_eq!(d.anchors[0].0, 0);
        // The last paragraph starts 34 bytes into 55: page 1 of 0..3.
        assert_eq!(d.anchors.last().unwrap().0, 1);
    }

    #[test]
    fn plain_text() {
        let d = build(Path::new("note.txt"), "Wrapped English\nlines here.\n\nSecond.\n", MarkupKind::Text, 1);
        assert_eq!(d.title, "note");
        assert_eq!(d.nodes.len(), 2);
        let Node::Paragraph { spans } = &d.nodes[0] else { panic!() };
        assert_eq!(spans[0].text, "Wrapped English lines here.");
        let d = build(Path::new("j.txt"), "　吾輩は猫である。\n　名前はまだ無い。\n", MarkupKind::Text, 1);
        assert_eq!(d.nodes.len(), 2);
        let Node::Paragraph { spans } = &d.nodes[0] else { panic!() };
        assert_eq!(spans[0].text, "吾輩は猫である。");
    }

    #[test]
    fn decoding() {
        assert_eq!(decode("a\r\nb".as_bytes()), "a\nb");
        assert_eq!(decode(b"\xef\xbb\xbfx"), "x");
        // 「日本」 in Shift_JIS.
        assert_eq!(decode(b"\x93\xfa\x96\x7b"), "日本");
    }
}
