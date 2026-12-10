//! Headless `check` and `ocr` (`StrataPDF-cli check ...`, `StrataPDF-cli ocr ...`):
//! find the documents of a library whose text layer is missing or poor, and write the
//! built-in OCR into them, so that they are searchable everywhere and StrataPDF never
//! reads them again.
//!
//! `check` assesses the text layer page by page (`strata_core::textlayer`). `ocr` reads
//! the pages that need it and writes the result as an invisible text layer with the OCR
//! record (`strata_core::ocr::write_searchable`), to a copy or over the input. Messages
//! are ASCII English, as in `convert.rs`.

use std::ffi::OsString;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use serde_json::json;
use strata_core::ocr::{Device, OcrEvent, OcrScope, OcrStore};
use strata_core::textlayer::{self, Assessment, PageLayer};

use crate::convert::{Engines, OcrKind, expand};

pub const CHECK_USAGE: &str = "\
StrataPDF-cli check - report what the text layer of documents is like.

USAGE:
    StrataPDF-cli check <INPUT>... [OPTIONS]

    For each input, one line on stdout: the pages without text (no-text), with text in
    fonts that cannot be read (broken-font), with another program's OCR text
    (foreign-ocr; poor when most of a page is misread), with StrataPDF's own OCR written
    into the file (strata-ocr), and what 'StrataPDF-cli ocr' would do. Inputs in which
    nothing needs OCR end in 'ok'.

OPTIONS:
        --json                One JSON object per line instead
        --password <PW>       Password of an encrypted PDF (or env STRATAPDF_PASSWORD)
    -h, --help                Show this help

EXIT STATUS:
    0 all inputs read, 1 some input could not be read, 2 usage error.
";

pub const OCR_USAGE: &str = "\
StrataPDF-cli ocr - write the built-in OCR into PDFs as an invisible text layer.

USAGE:
    StrataPDF-cli ocr <INPUT>... (--in-place | -o <DIR>) [OPTIONS]

    Pages without a usable text layer are read with NDLOCR-Lite (Japanese and English,
    vertical text; or Stockmark-OCR, --ocr-engine accurate), and the text is written into
    the PDF as invisible text over the page,
    so that any PDF reader can search and copy it. Each such page also keeps StrataPDF's
    OCR record (/PieceInfo /StrataPDF), so StrataPDF never reads it again. Where another
    program's OCR text is replaced, that hidden text is taken out first, as long as the
    page then looks exactly as before (checked by drawing it). The page images are not
    changed. Pages already read by StrataPDF are skipped, so a second run does nothing
    (with --ocr-engine accurate, pages the standard OCR read are read again).

OUTPUT:
        --in-place            Replace each input; its modification time is kept. The new
                              file is written next to it first and checked.
    -o, --out-dir <DIR>       Write <DIR>\\<name>.pdf instead (only inputs that change).
    One line per input on stdout (or JSON with --json); progress goes to stderr.

OPTIONS:
        --scope <SCOPE>       auto (default): what 'check' suggests: needed when some
                              pages have no usable text, scans when the other program's
                              OCR text reads poorly as a whole.
                              needed: pages without text, with unreadable fonts, or with
                              mostly misread OCR text. scans: every scanned page (other
                              programs' OCR text is replaced). all: every page.
        --ocr-engine <E>      standard (default, NDLOCR-Lite) or accurate (Stockmark-OCR:
                              fewer misreadings, 5-20 s a page on a GPU, 1-2 minutes on
                              the CPU; downloads about 1 GB on first use)
        --ocr-device <DEV>    gpu (default; falls back to CPU) or cpu
        --json                One JSON object per line
        --password <PW>       Password of an encrypted PDF (or env STRATAPDF_PASSWORD).
                              The output is written without encryption.
    -q, --quiet               No progress messages
    -h, --help                Show this help

EXIT STATUS:
    0 all inputs done, 1 some input failed, 2 usage error.
";

struct Args {
    inputs: Vec<PathBuf>,
    json: bool,
    password: Option<String>,
    quiet: bool,
    // ocr
    scope: Option<OcrScope>,
    in_place: bool,
    out_dir: Option<PathBuf>,
    device: Device,
    engine: OcrKind,
}

/// Run `check` or `ocr` (`argv` starts with the command); returns the exit code.
pub fn run(argv: Vec<OsString>) -> i32 {
    let ocr = argv.first().and_then(|a| a.to_str()) == Some("ocr");
    let args = match parse(argv.into_iter().skip(1), ocr) {
        Ok(Some(a)) => a,
        Ok(None) => return 0,
        Err(e) => {
            eprintln!("error: {e}\nRun 'StrataPDF-cli {} --help' for usage.", if ocr { "ocr" } else { "check" });
            return 2;
        }
    };
    strata_core::fonts::install();
    let mut engines = Engines::default();
    let mut failed = 0;
    let mut stdout = std::io::stdout().lock();
    for input in &args.inputs {
        let line = if ocr { burn(input, &args, &mut engines) } else { check(input, &args) };
        match line {
            Ok(l) => {
                let _ = writeln!(stdout, "{l}");
                let _ = stdout.flush();
            }
            Err(e) => {
                failed += 1;
                if args.json {
                    let _ = writeln!(stdout, "{}", json!({ "path": input.display().to_string(), "error": e }));
                    let _ = stdout.flush();
                } else {
                    eprintln!("error: {}: {e}", input.display());
                }
            }
        }
    }
    if failed > 0 {
        if args.inputs.len() > 1 {
            eprintln!("{failed} of {} inputs failed", args.inputs.len());
        }
        return 1;
    }
    0
}

fn parse(argv: impl Iterator<Item = OsString>, ocr: bool) -> Result<Option<Args>, String> {
    let usage = if ocr { OCR_USAGE } else { CHECK_USAGE };
    let mut it = argv.peekable();
    let mut a = Args {
        inputs: Vec::new(),
        json: false,
        password: std::env::var("STRATAPDF_PASSWORD").ok(),
        quiet: false,
        scope: None,
        in_place: false,
        out_dir: None,
        device: Device::Gpu,
        engine: OcrKind::Standard,
    };
    let mut patterns = Vec::new();
    while let Some(arg) = it.next() {
        let Some(s) = arg.to_str().map(str::to_string) else {
            patterns.push(PathBuf::from(arg));
            continue;
        };
        let (name, inline) = match s.split_once('=') {
            Some((n, v)) if n.starts_with("--") => (n.to_string(), Some(v.to_string())),
            _ => (s.clone(), None),
        };
        let mut value = |what: &str| -> Result<String, String> {
            if let Some(v) = &inline {
                return Ok(v.clone());
            }
            it.next().and_then(|v| v.into_string().ok()).ok_or_else(|| format!("{name} needs {what}"))
        };
        match name.as_str() {
            "-h" | "--help" | "/?" => {
                print!("{usage}");
                return Ok(None);
            }
            "--json" => a.json = true,
            "--password" => a.password = Some(value("a password")?),
            "-q" | "--quiet" => a.quiet = true,
            "--scope" if ocr => {
                a.scope = match value("a scope")?.as_str() {
                    "auto" => None,
                    "needed" => Some(OcrScope::Needed),
                    "scans" => Some(OcrScope::Scans),
                    "all" => Some(OcrScope::All),
                    v => return Err(format!("--scope: unknown scope '{v}' (auto, needed, scans, all)")),
                }
            }
            "--in-place" if ocr => a.in_place = true,
            "-o" | "--out-dir" | "--output-dir" if ocr => a.out_dir = Some(PathBuf::from(value("a folder")?)),
            "--ocr-device" if ocr => {
                a.device = match value("gpu or cpu")?.as_str() {
                    "gpu" => Device::Gpu,
                    "cpu" => Device::Cpu,
                    v => return Err(format!("--ocr-device: unknown device '{v}' (gpu, cpu)")),
                }
            }
            "--ocr-engine" if ocr => a.engine = OcrKind::parse(&value("standard or accurate")?)?,
            "--" => patterns.extend(it.by_ref().map(PathBuf::from)),
            _ if s.starts_with('-') && s.len() > 1 => return Err(format!("unknown option '{s}'")),
            _ => patterns.push(PathBuf::from(arg)),
        }
    }
    if patterns.is_empty() {
        return Err("no input file".into());
    }
    if ocr && a.in_place == a.out_dir.is_some() {
        return Err("give either --in-place or --out-dir".into());
    }
    for p in patterns {
        a.inputs.extend(expand(&p)?);
    }
    Ok(Some(a))
}

fn scope_name(s: Option<OcrScope>) -> Option<&'static str> {
    s.map(|s| match s {
        OcrScope::Needed => "needed",
        OcrScope::Scans => "scans",
        OcrScope::All => "all",
    })
}

fn assessment_json(path: &Path, a: &Assessment) -> serde_json::Value {
    json!({
        "path": path.display().to_string(),
        "pages": a.pages.len(),
        "no_text": a.count(PageLayer::NoText),
        "outlined": a.count(PageLayer::Outlined),
        "broken_font": a.count(PageLayer::BrokenFont),
        "foreign_ocr": a.count(PageLayer::Foreign),
        "poor_pages": a.poor_pages(),
        "strata_ocr": a.count(PageLayer::Ours),
        "quality": a.quality.map(|q| json!({ "pages": q.pages, "japanese": q.japanese(), "en_rate": q.en_rate(), "ja_rate": q.ja_rate(), "poor": q.poor() })),
        "findings": a.findings(),
        "scope": scope_name(a.suggested_scope()),
    })
}

fn check(input: &Path, a: &Args) -> Result<String, String> {
    let r = textlayer::assess(input, a.password.as_deref())?;
    if a.json {
        return Ok(assessment_json(input, &r).to_string());
    }
    let mut parts = vec![format!("{} pages", r.pages.len())];
    for (layer, n) in [PageLayer::NoText, PageLayer::Outlined, PageLayer::BrokenFont, PageLayer::Foreign, PageLayer::Ours].map(|l| (l, r.count(l))) {
        if n > 0 {
            parts.push(format!("{} {n}", layer.name()));
        }
    }
    if r.poor_pages() > 0 {
        parts.push(format!("poor {}", r.poor_pages()));
    }
    if let Some(q) = r.quality {
        let rate = if q.japanese() { q.ja_rate().map(|x| format!("{:.1}% of Japanese characters suspect", x * 100.0)) } else { q.en_rate().map(|x| format!("{:.1}% of words unknown", x * 100.0)) };
        if let Some(rate) = rate {
            parts.push(rate);
        }
    }
    let verdict = match scope_name(r.suggested_scope()) {
        Some(s) => format!("{} -> ocr --scope {s}", r.findings().join(",")),
        None => "ok".into(),
    };
    Ok(format!("{}: {}; {verdict}", input.display(), parts.join(", ")))
}

/// Replace `input` by `tmp`, keeping the modification time of `input`.
fn replace_keeping_mtime(input: &Path, tmp: &Path) -> Result<(), String> {
    let mtime = std::fs::metadata(input).and_then(|m| m.modified()).map_err(|e| e.to_string())?;
    let mut tries = 0;
    loop {
        match std::fs::rename(tmp, input) {
            Ok(()) => break,
            // Another program (a virus scanner, a sync client) may hold the file a moment.
            Err(_) if tries < 10 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(300));
            }
            Err(e) => return Err(format!("cannot replace the input: {e}")),
        }
    }
    std::fs::OpenOptions::new().write(true).open(input).and_then(|f| f.set_modified(mtime)).map_err(|e| format!("replaced, but the modification time was not kept: {e}"))
}

fn burn(input: &Path, a: &Args, engines: &mut Engines) -> Result<String, String> {
    let t = Instant::now();
    let pw = a.password.as_deref();
    let before = textlayer::assess(input, pw)?;
    let scope = a.scope.or_else(|| before.suggested_scope());
    let base = json!({ "path": input.display().to_string(), "findings": before.findings(), "scope": scope_name(scope) });
    let done = |mut v: serde_json::Value, text: String| -> String {
        if a.json {
            v["seconds"] = json!((t.elapsed().as_secs_f32() * 10.0).round() / 10.0);
            v.to_string()
        } else {
            format!("{}: {text}", input.display())
        }
    };
    let Some(scope) = scope else {
        let mut v = base;
        v["result"] = json!("ok");
        return Ok(done(v, "nothing to read".into()));
    };
    if !input.extension().is_some_and(|e| e.eq_ignore_ascii_case("pdf")) {
        return Err("only PDF files can take a text layer".into());
    }
    let engine = engines.ocr(a.device, a.engine, a.quiet)?;
    let store = OcrStore::embedded(input, pw);
    let tty = !a.quiet && std::io::stderr().is_terminal();
    if !a.quiet {
        eprintln!("{}: {} pages, scope {}", input.display(), before.pages.len(), scope_name(Some(scope)).unwrap_or(""));
    }
    let mut errors = Vec::new();
    let read = strata_core::ocr::ocr_document(input, pw, scope, engine.as_ref(), &store, &AtomicBool::new(false), &mut |ev| match ev {
        OcrEvent::Progress { done, total } if tty => eprint!("\r  OCR {done}/{total} pages"),
        OcrEvent::Error(e) => errors.push(e),
        _ => {}
    })?;
    if tty {
        eprint!("\r                              \r");
    }
    for e in &errors {
        eprintln!("  OCR error: {e}");
    }
    if read.is_empty() {
        let mut v = base;
        v["result"] = json!("unchanged");
        v["ocr_errors"] = json!(errors);
        return Ok(done(v, "no page to read".into()));
    }

    let name = input.file_name().ok_or("the input has no file name")?;
    let (tmp, dest) = if a.in_place {
        let dir = input.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        (dir.join(format!(".{}.strata-ocr-tmp", name.to_string_lossy())), input.to_path_buf())
    } else {
        let dir = a.out_dir.as_ref().expect("checked in parse");
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let dest = dir.join(name);
        if std::path::absolute(&dest).ok() == std::path::absolute(input).ok() {
            return Err("the output would replace the input; use --in-place".into());
        }
        (dir.join(format!(".{}.strata-ocr-tmp", name.to_string_lossy())), dest)
    };
    let report = match strata_core::ocr::write_searchable(input, pw, &store, Some(&read), &tmp) {
        Ok(r) => r,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
    };
    // The new file must open, with as many pages, and with the pages just written.
    let after = match textlayer::assess(&tmp, None) {
        Ok(r) if r.pages.len() == before.pages.len() && r.count(PageLayer::Ours) >= before.count(PageLayer::Ours) + report.pages + report.empty => r,
        Ok(r) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("the written file does not check out ({} pages, {} with StrataPDF OCR)", r.pages.len(), r.count(PageLayer::Ours)));
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("the written file does not open: {e}"));
        }
    };
    let size_before = std::fs::metadata(input).map(|m| m.len()).unwrap_or(0);
    let size_after = std::fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0);
    let placed = if a.in_place {
        replace_keeping_mtime(input, &tmp)
    } else {
        std::fs::rename(&tmp, &dest).map_err(|e| format!("{}: {e}", dest.display()))
    };
    if let Err(e) = placed {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    let mut v = base;
    v["result"] = json!("written");
    v["output"] = json!(dest.display().to_string());
    v["pages"] = json!(before.pages.len());
    v["ocr_pages"] = json!(read.len());
    v["layer_pages"] = json!(report.pages);
    v["empty_pages"] = json!(report.empty);
    v["replaced"] = json!(report.replaced);
    v["kept_hidden"] = json!(report.kept_hidden);
    v["removed"] = json!({ "invisible": report.removed.invisible, "transparent": report.removed.transparent, "covered": report.removed.covered });
    v["findings_after"] = json!(after.findings());
    v["bytes_before"] = json!(size_before);
    v["bytes_after"] = json!(size_after);
    v["ocr_errors"] = json!(errors);
    let mut text = format!("{} of {} pages read, text layer on {}", read.len(), before.pages.len(), report.pages);
    if report.empty > 0 {
        text += &format!(", no text found on {}", report.empty);
    }
    if report.replaced > 0 {
        text += &format!(", other OCR text replaced on {}", report.replaced);
    }
    if report.kept_hidden > 0 {
        text += &format!(", other OCR text kept on {} (taking it out changed the page)", report.kept_hidden);
    }
    text += &format!("; {:.1} -> {:.1} MB", size_before as f64 / 1e6, size_after as f64 / 1e6);
    if !a.in_place {
        text += &format!(" -> {}", dest.display());
    }
    Ok(done(v, text))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_err(args: &[&str], ocr: bool) -> String {
        match parse(args.iter().map(OsString::from), ocr) {
            Err(e) => e,
            Ok(_) => panic!("{args:?} should not parse"),
        }
    }

    #[test]
    fn ocr_needs_exactly_one_destination() {
        assert!(parse_err(&["a.pdf"], true).contains("--in-place or --out-dir"));
        assert!(parse_err(&["a.pdf", "--in-place", "-o", "out"], true).contains("--in-place or --out-dir"));
    }

    #[test]
    fn rejects_unknown_values_and_ocr_options_on_check() {
        assert!(parse_err(&["a.pdf", "--in-place", "--scope", "most"], true).contains("unknown scope"));
        assert!(parse_err(&["a.pdf", "--in-place", "--ocr-device=npu"], true).contains("unknown device"));
        assert!(parse_err(&["a.pdf", "--in-place", "--ocr-engine=best"], true).contains("unknown engine"));
        assert!(parse_err(&["a.pdf", "--ocr-engine", "accurate"], false).contains("unknown option"));
        assert!(parse_err(&["a.pdf", "--scope", "all"], false).contains("unknown option"));
        assert!(parse_err(&["--json"], false).contains("no input"));
    }
}
