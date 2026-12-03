//! page_turn <list>... [--turns 0,90,180,270] [--text] [--gpu]: how the engine finds
//! the pages of the lists (a page image in the first column of each line) when they
//! are turned clockwise by each of the turns. Prints a table of the turn found
//! against the one expected (the turn back) and the time the decision took. With
//! `--text`, each turned page is also read whole and its text compared with the
//! reading of the page upright (1.0: the same text).
use strata_ocr::{models, ndl::NdlOcr, Device, OcrEngine};

fn turned(img: &image::RgbImage, t: u16) -> image::RgbImage {
    match t {
        90 => image::imageops::rotate90(img),
        180 => image::imageops::rotate180(img),
        270 => image::imageops::rotate270(img),
        _ => img.clone(),
    }
}

/// Share of the characters two readings have in common (edit distance, white space
/// left out).
fn likeness(a: &str, b: &str) -> f32 {
    let a: Vec<char> = a.chars().filter(|c| !c.is_whitespace()).collect();
    let b: Vec<char> = b.chars().filter(|c| !c.is_whitespace()).collect();
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cur = row[j + 1];
            row[j + 1] = (prev + (ca != cb) as usize).min(row[j] + 1).min(cur + 1);
            prev = cur;
        }
    }
    1.0 - row[b.len()] as f32 / a.len().max(b.len()) as f32
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut turns = vec![0u16, 90, 180, 270];
    let (mut text, mut dev, mut lists) = (false, Device::Cpu, Vec::new());
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--turns" => turns = it.next().expect("turns").split(',').map(|t| t.parse().unwrap()).collect(),
            "--text" => text = true,
            "--gpu" => dev = Device::Gpu,
            _ => lists.push(a.clone()),
        }
    }
    let set = models::set("ndlocr-lite").unwrap();
    let ocr = NdlOcr::load(&set, dev).unwrap();
    let mut table = std::collections::BTreeMap::<(u16, u16), usize>::new();
    let (mut secs, mut n) = (0.0f64, 0usize);
    for list in &lists {
        for row in std::fs::read_to_string(list).unwrap().lines() {
            let Some(path) = row.split('\t').next().filter(|p| !p.trim().is_empty()) else { continue };
            let img = image::open(path.trim()).unwrap().to_rgb8();
            let upright = if text { Some(ocr.recognize(&img).unwrap().text()) } else { None };
            let mut out = Vec::new();
            for &t in &turns {
                let page = turned(&img, t);
                let start = std::time::Instant::now();
                let found = ocr.turn_of(&page).unwrap();
                secs += start.elapsed().as_secs_f64();
                n += 1;
                let expected = (360 - t) % 360;
                *table.entry((expected, found)).or_default() += 1;
                let mut cell = format!("{t}->{found}{}", if found == expected { "" } else { "!" });
                if let Some(up) = &upright {
                    let read = ocr.recognize(&page).unwrap().text();
                    cell.push_str(&format!(" {:.2}", likeness(up, &read)));
                }
                out.push(cell);
            }
            println!("{}\t{}", std::path::Path::new(path.trim()).file_name().unwrap().to_string_lossy(), out.join("\t"));
        }
    }
    println!("expected -> found: count");
    for ((e, f), c) in &table {
        println!("  {e:>3} -> {f:>3}: {c}{}", if e == f { "" } else { "  (wrong)" });
    }
    println!("decision: {:.3} s per page ({n} pages)", secs / n.max(1) as f64);
}
