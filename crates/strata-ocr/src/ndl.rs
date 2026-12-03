//! Rust port of the NDLOCR-Lite inference pipeline (ndl-lab/ndlocr-lite, CC BY 4.0).
//!
//! 1. DEIM detects text blocks, lines (with a coarse length class) and other
//!    regions on the page padded to a square.
//! 2. PARSeq reads each line; the length class picks the 30-, 50- or
//!    100-character model, escalating when the result is long. Vertical lines
//!    are rotated 90° counter-clockwise before recognition.
//! 3. Lines are grouped into their text blocks and ordered by XY-cut.

use std::path::Path;

use image::{RgbImage, imageops};
use ndarray::Array4;
use ort::session::Session;
use ort::session::builder::GraphOptimizationLevel;
use ort::value::Tensor;
use parking_lot::Mutex;

use crate::models::ModelSet;
use crate::order;
use crate::{Device, LineKind, OcrEngine, OcrError, OcrLine, OcrPage, OcrRegion, RegionKind};

/// The engine's name with the version of its models, recorded with every page read:
/// pages read by another version can be told (and are read again when asked for).
/// `r2`: text inside figures and tables is read too. `r3`: pages printed sideways or
/// scanned upside down are turned upright first.
pub const ENGINE: &str = "NDLOCR-Lite 2.0.0 r3";

const DET_CONF: f32 = 0.25;
/// Lines read both ways to tell how a page is turned ([`NdlOcr::page_turn`]).
const TURN_SAMPLES: usize = 8;
const MEAN: [f32; 3] = [0.485, 0.456, 0.406];
const STD: [f32; 3] = [0.229, 0.224, 0.225];

/// Class names of `ndl.yaml`, index = label - 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
    Line(LineKind),
    Region(RegionKind),
}

fn class_of(i: i64) -> Option<Class> {
    use Class::*;
    Some(match i {
        0 => Region(RegionKind::TextBlock),
        1 => Line(LineKind::Main),
        2 => Line(LineKind::Caption),
        3 => Line(LineKind::Advert),
        4 => Line(LineKind::Note),
        5 => Line(LineKind::InlineNote),
        6 => Region(RegionKind::Figure),
        7 => Region(RegionKind::Advert),
        8 => Region(RegionKind::Header),
        9 => Region(RegionKind::Folio),
        10 => Region(RegionKind::Ruby),
        11 => Region(RegionKind::Chart),
        12 => Region(RegionKind::Equation),
        13 => Region(RegionKind::ChemicalFormula),
        14 => Region(RegionKind::Latin),
        15 => Region(RegionKind::Table),
        16 => Line(LineKind::Title),
        _ => return None,
    })
}

struct Recognizer {
    session: Mutex<Session>,
    width: u32,
    height: u32,
}

pub struct NdlOcr {
    det: Mutex<Session>,
    det_size: u32,
    rec30: Recognizer,
    rec50: Recognizer,
    rec100: Recognizer,
    charset: Vec<char>,
    pub device_used: Device,
}

pub(crate) fn session(path: &Path, device: Device) -> Result<(Session, Device), OcrError> {
    let mut b = Session::builder()?.with_optimization_level(GraphOptimizationLevel::Level3).map_err(|e| OcrError::Inference(e.to_string()))?;
    let mut used = Device::Cpu;
    if device == Device::Gpu {
        // DirectML requires sequential execution and no memory pattern.
        b = b
            .with_parallel_execution(false)
            .map_err(|e| OcrError::Inference(e.to_string()))?
            .with_memory_pattern(false)
            .map_err(|e| OcrError::Inference(e.to_string()))?;
        match b.with_execution_providers([ort::ep::DirectML::default().build().error_on_failure()]) {
            Ok(nb) => {
                b = nb;
                used = Device::Gpu;
            }
            Err(e) => {
                log::warn!("DirectML unavailable, using CPU: {e}");
                b = e.recover();
            }
        }
    }
    let s = b.commit_from_file(path)?;
    Ok((s, used))
}

/// Parse `charset_train` from NDLmoji.yaml (a double-quoted YAML scalar).
fn load_charset(path: &Path) -> Result<Vec<char>, OcrError> {
    let s = std::fs::read_to_string(path)?;
    let start = s.find("charset_train:").ok_or_else(|| OcrError::Inference("charset_train missing".into()))?;
    let rest = &s[start..];
    let q = rest.find('"').ok_or_else(|| OcrError::Inference("bad charset".into()))?;
    let mut out = Vec::new();
    let mut it = rest[q + 1..].chars();
    while let Some(c) = it.next() {
        match c {
            '"' => break,
            '\\' => match it.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('u') => {
                    let h: String = it.by_ref().take(4).collect();
                    if let Some(ch) = u32::from_str_radix(&h, 16).ok().and_then(char::from_u32) {
                        out.push(ch);
                    }
                }
                Some(other) => out.push(other),
                None => break,
            },
            _ => out.push(c),
        }
    }
    Ok(out)
}

fn input_hw(s: &Session) -> (u32, u32) {
    let shape = s.inputs()[0].dtype().tensor_shape().map(|s| s.to_vec()).unwrap_or_default();
    let h = shape.get(2).copied().unwrap_or(0).max(1) as u32;
    let w = shape.get(3).copied().unwrap_or(0).max(1) as u32;
    (h, w)
}

impl NdlOcr {
    pub fn load(set: &ModelSet, device: Device) -> Result<NdlOcr, OcrError> {
        if !set.is_installed() {
            return Err(OcrError::NotInstalled(set.title.clone()));
        }
        // DEIM's post-processing (TopK/GatherElements) returns no detections
        // under DirectML, so the detector always runs on the CPU.
        let (det, _) = session(&set.path("deim.onnx"), Device::Cpu)?;
        let used = device;
        let (det_size, _) = input_hw(&det);
        let mut used = used;
        let mut rec = |name: &str| -> Result<Recognizer, OcrError> {
            let (s, u) = session(&set.path(name), device)?;
            used = u;
            let (h, w) = input_hw(&s);
            Ok(Recognizer { session: Mutex::new(s), width: w, height: h })
        };
        Ok(NdlOcr {
            det: Mutex::new(det),
            det_size,
            rec30: rec("parseq30.onnx")?,
            rec50: rec("parseq50.onnx")?,
            rec100: rec("parseq100.onnx")?,
            charset: load_charset(&set.path("NDLmoji.yaml"))?,
            device_used: used,
        })
    }

    fn detect(&self, img: &RgbImage) -> Result<Vec<(Class, [f32; 4], f32, f32)>, OcrError> {
        let (w, h) = img.dimensions();
        let side = w.max(h);
        let mut padded = RgbImage::new(side, side);
        imageops::replace(&mut padded, img, 0, 0);
        let n = self.det_size;
        let resized = imageops::resize(&padded, n, n, imageops::FilterType::CatmullRom);
        let mut arr = Array4::<f32>::zeros((1, 3, n as usize, n as usize));
        for (x, y, p) in resized.enumerate_pixels() {
            for c in 0..3 {
                arr[[0, c, y as usize, x as usize]] = (p[c] as f32 / 255.0 - MEAN[c]) / STD[c];
            }
        }
        let sizes = ndarray::Array2::<i64>::from_shape_vec((1, 2), vec![n as i64, n as i64]).unwrap();
        let mut s = self.det.lock();
        let out = s.run(ort::inputs!["images" => Tensor::from_array(arr)?, "orig_target_sizes" => Tensor::from_array(sizes)?])?;
        let labels: Vec<i64> = match out["labels"].try_extract_array::<i64>() {
            Ok(a) => a.iter().copied().collect(),
            Err(_) => out["labels"].try_extract_array::<f32>()?.iter().map(|v| *v as i64).collect(),
        };
        let boxes: Vec<f32> = out["boxes"].try_extract_array::<f32>()?.iter().copied().collect();
        let scores: Vec<f32> = out["scores"].try_extract_array::<f32>()?.iter().copied().collect();
        let counts: Vec<f32> = match out.get("char_count") {
            Some(v) => match v.try_extract_array::<f32>() {
                Ok(a) => a.iter().copied().collect(),
                Err(_) => v.try_extract_array::<i64>()?.iter().map(|x| *x as f32).collect(),
            },
            None => vec![100.0; scores.len()],
        };
        let scale = side as f32 / n as f32;
        let mut dets = Vec::new();
        for i in 0..scores.len() {
            if scores[i] <= DET_CONF {
                continue;
            }
            let Some(cls) = class_of(labels[i] - 1) else { continue };
            let b = &boxes[i * 4..i * 4 + 4];
            // Integer boxes as in the reference implementation (truncation).
            let bb = [
                ((b[0] * scale).trunc()).clamp(0.0, side as f32).min(w as f32),
                ((b[1] * scale).trunc()).clamp(0.0, side as f32).min(h as f32),
                ((b[2] * scale).trunc()).clamp(0.0, side as f32).min(w as f32),
                ((b[3] * scale).trunc()).clamp(0.0, side as f32).min(h as f32),
            ];
            if bb[2] - bb[0] < 1.0 || bb[3] - bb[1] < 1.0 {
                continue;
            }
            dets.push((cls, bb, scores[i], counts.get(i).copied().unwrap_or(100.0)));
        }
        Ok(dets)
    }

    /// Lines inside the figure, chart and table regions of a page, as (box, confidence,
    /// length class). The detector labels such a region and returns no lines in it (a
    /// table of 40 rows came back as its title alone; the labels of a map, as nothing),
    /// but finds them in strips of the region on their own: full width and about a third
    /// of it high (on vertical pages turned the other way), overlapping by more than a
    /// line. A line cut by a strip's edge is whole in the next strip. Lines that overlap
    /// one in `found` are left out.
    fn lines_in_figures(&self, img: &RgbImage, regions: &[OcrRegion], found: &[[f32; 4]], vertical: bool) -> Result<Vec<([f32; 4], f32, f32)>, OcrError> {
        let (w, h) = (img.width() as f32, img.height() as f32);
        let area = |r: &[f32; 4]| ((r[2] - r[0]) * (r[3] - r[1])).max(0.0);
        let mut figs: Vec<[f32; 4]> = regions.iter().filter(|r| matches!(r.kind, RegionKind::Figure | RegionKind::Chart | RegionKind::Table)).map(|r| r.bbox).collect();
        figs.sort_by(|a, b| area(b).total_cmp(&area(a)));
        let mut chosen: Vec<[f32; 4]> = Vec::new();
        for f in figs {
            // (Not an icon or a logo, nor the Chart that repeats a Figure.)
            if f[2] - f[0] < 48.0 || f[3] - f[1] < 48.0 || area(&f) < w * h * 0.01 || chosen.iter().any(|c| overlap(c, &f) > 0.8) {
                continue;
            }
            chosen.push(f);
        }
        const PAD: f32 = 6.0;
        let mut out: Vec<([f32; 4], f32, f32)> = Vec::new();
        for f in chosen {
            let r = [(f[0] - PAD).max(0.0), (f[1] - PAD).max(0.0), (f[2] + PAD).min(w), (f[3] + PAD).min(h)];
            // Strips follow each other along y (along x on vertical pages).
            let (a0, a1, across) = if vertical { (r[0], r[2], r[3] - r[1]) } else { (r[1], r[3], r[2] - r[0]) };
            let len = (across * 0.3).max(160.0);
            let lap = (len * 0.25).max(48.0);
            let n = if a1 - a0 <= len { 1 } else { ((a1 - a0 - lap) / (len - lap)).ceil() as usize };
            let step = if n > 1 { (a1 - a0 - len) / (n - 1) as f32 } else { 0.0 };
            for i in 0..n {
                let (s0, s1) = if n > 1 { (a0 + step * i as f32, a0 + step * i as f32 + len) } else { (a0, a1) };
                let strip = if vertical { [s0, r[1], s1, r[3]] } else { [r[0], s0, r[2], s1] };
                let (x0, y0) = (strip[0] as u32, strip[1] as u32);
                let (x1, y1) = ((strip[2] as u32).min(img.width()), (strip[3] as u32).min(img.height()));
                if x1 <= x0 + 8 || y1 <= y0 + 8 {
                    continue;
                }
                let crop = imageops::crop_imm(img, x0, y0, x1 - x0, y1 - y0).to_image();
                let (e0, e1) = if vertical { (x0 as f32, x1 as f32) } else { (y0 as f32, y1 as f32) };
                for (cls, b, conf, count) in self.detect(&crop)? {
                    if !matches!(cls, Class::Line(_)) {
                        continue;
                    }
                    let bb = [b[0] + x0 as f32, b[1] + y0 as f32, b[2] + x0 as f32, b[3] + y0 as f32];
                    let (lo, hi) = if vertical { (bb[0], bb[2]) } else { (bb[1], bb[3]) };
                    if (i > 0 && lo <= e0 + 2.0) || (i + 1 < n && hi >= e1 - 2.0) {
                        continue;
                    }
                    out.push((bb, conf, count));
                }
            }
        }
        // The most confident of overlapping candidates (the same line seen in two strips).
        out.sort_by(|a, b| b.1.total_cmp(&a.1));
        let mut kept: Vec<([f32; 4], f32, f32)> = Vec::new();
        for l in out {
            if !found.iter().any(|f| overlap(f, &l.0) > 0.4) && !kept.iter().any(|k| overlap(&k.0, &l.0) > 0.4) {
                kept.push(l);
            }
        }
        Ok(kept)
    }

    /// The page's turn ([`page_turn`](Self::page_turn)), for diagnosis.
    #[doc(hidden)]
    pub fn turn_of(&self, img: &RgbImage) -> Result<u16, OcrError> {
        let dets = self.detect(img)?;
        self.page_turn(img, &dets)
    }

    /// How the page's text is turned: the clockwise turn (0, 90, 180 or 270) that sets it
    /// upright. The middle stretches of its longest lines are read the way they lie and
    /// the other way they could run, and the page turns when the other way reads with
    /// clearly more certainty on most of them (the certainty of a reading: the mean
    /// probability of its characters). Horizontal lines are read as they are and
    /// upside down. Vertical ones are read turned to the left, their usual reading
    /// (Japanese set vertically, or text running down), and turned to the right (text
    /// running up: a table printed sideways). A page of Latin text running down turns
    /// too: its lines read either way, but the detector finds them better upright.
    fn page_turn(&self, img: &RgbImage, dets: &[(Class, [f32; 4], f32, f32)]) -> Result<u16, OcrError> {
        let mut found: Vec<&(Class, [f32; 4], f32, f32)> = dets.iter().filter(|d| matches!(d.0, Class::Line(_))).collect();
        found.sort_by(|a, b| b.2.total_cmp(&a.2));
        let mut lines: Vec<[f32; 4]> = Vec::new();
        for d in found {
            if !lines.iter().any(|k| overlap(k, &d.1) > 0.4) {
                lines.push(d.1);
            }
        }
        let along = |b: &[f32; 4]| (b[2] - b[0]).max(b[3] - b[1]);
        let across = |b: &[f32; 4]| (b[2] - b[0]).min(b[3] - b[1]);
        let runs_down = |b: &[f32; 4]| b[3] - b[1] > b[2] - b[0];
        // Lines of several characters, large enough to read.
        lines.retain(|b| along(b) >= across(b) * 4.0 && across(b) >= 8.0);
        let vertical = lines.iter().filter(|b| runs_down(b)).count() * 2 > lines.len();
        lines.retain(|b| runs_down(b) == vertical);
        lines.sort_by(|a, b| along(b).total_cmp(&along(a)));
        lines.truncate(TURN_SAMPLES);
        let debug = std::env::var("STRATA_OCR_DEBUG").is_ok();
        let started = std::time::Instant::now();
        let (mut votes, mut gain, mut latin, mut n) = (0usize, 0.0f32, 0usize, 0usize);
        for b in &lines {
            let Some(piece) = middle_of(img, b, 16.0) else { continue };
            let (text, sure) = self.read_scored(&self.rec30, &piece)?;
            // (No reading of the other way can beat one this sure by a vote's margin:
            // it is not read, and counts as no gain.)
            let (other_text, other_sure) = if sure > 0.95 {
                (String::new(), sure)
            } else {
                let other = if vertical { imageops::rotate90(&piece) } else { imageops::rotate180(&piece) };
                self.read_scored(&self.rec30, &other)?
            };
            if debug {
                eprintln!("turn sample {sure:.3} {text} | other {other_sure:.3} {other_text}");
            }
            n += 1;
            // (A reading of the other way that is no text, the dots of a map's
            // pattern read as "・・・・", is no evidence for turning.)
            if other_sure == sure || wordlike(&other_text) {
                votes += (other_sure > sure + 0.05) as usize;
                gain += other_sure - sure;
            }
            latin += latin_text(&text) as usize;
            // An upright page shows in its first lines: none reads better the other
            // way, and too few are Latin to turn a page of them running down.
            if n == 4 && votes == 0 && (!vertical || latin <= 1) {
                break;
            }
        }
        let turn = if n < 2 {
            0
        } else if (votes * 3 >= n * 2 && gain > 0.1 * n as f32) || (votes * 2 >= n && gain > 0.2 * n as f32) {
            // (Half the lines suffice when the gain is large: an upside-down scan of
            // a book reads its rules and leaders, "-----" and "......", with
            // certainty either way. Upright pages gave no line to the other way.)
            if vertical { 90 } else { 180 }
        } else if vertical && votes == 0 && latin * 3 >= n * 2 {
            270
        } else {
            0
        };
        if debug {
            eprintln!("turn: {turn} ({n} samples, {votes} for the other way, mean gain {:.3}, {latin} Latin, {} ms)", gain / n.max(1) as f32, started.elapsed().as_millis());
        }
        Ok(turn)
    }

    fn read(&self, r: &Recognizer, line: &RgbImage) -> Result<String, OcrError> {
        Ok(self.read_scored(r, line)?.0)
    }

    /// The reading, and how sure the model was of it: the mean, over its characters
    /// and the end, of the probability each step gave the class it chose.
    fn read_scored(&self, r: &Recognizer, line: &RgbImage) -> Result<(String, f32), OcrError> {
        let (w, h) = line.dimensions();
        let img = if h as f32 > w as f32 * 0.8 { imageops::rotate270(line) } else { line.clone() };
        let resized = resize_bilinear_cv(&img, r.width, r.height);
        let mut arr = Array4::<f32>::zeros((1, 3, r.height as usize, r.width as usize));
        for y in 0..r.height as usize {
            for x in 0..r.width as usize {
                // BGR order, scaled to [-1, 1].
                for c in 0..3 {
                    arr[[0, c, y, x]] = resized[(y * r.width as usize + x) * 3 + (2 - c)] / 127.5 - 1.0;
                }
            }
        }
        let mut s = r.session.lock();
        let out = s.run(ort::inputs![Tensor::from_array(arr)?])?;
        let logits = out[0].try_extract_array::<f32>()?;
        let shape = logits.shape().to_vec();
        let (steps, classes) = (shape[1], shape[2]);
        let flat: Vec<f32> = logits.iter().copied().collect();
        let mut text = String::new();
        let (mut sure, mut n) = (0.0f32, 0usize);
        for t in 0..steps {
            let row = &flat[t * classes..(t + 1) * classes];
            let (best, top) = row.iter().enumerate().fold((0usize, f32::NEG_INFINITY), |acc, (i, &v)| if v > acc.1 { (i, v) } else { acc });
            // Softmax of the chosen class (classes far below it add nothing).
            sure += 1.0 / row.iter().map(|&v| v - top).filter(|&d| d > -20.0).map(f32::exp).sum::<f32>();
            n += 1;
            if best == 0 {
                break;
            }
            if let Some(&c) = self.charset.get(best - 1) {
                text.push(c);
            }
        }
        Ok((text, if n > 0 { sure / n as f32 } else { 0.0 }))
    }

    /// The line read by each recognizer (30, 50 and 100 characters), for diagnosis.
    #[doc(hidden)]
    pub fn read_with_each(&self, line: &RgbImage) -> Result<[String; 3], OcrError> {
        Ok([self.read(&self.rec30, line)?, self.read(&self.rec50, line)?, self.read(&self.rec100, line)?])
    }

    /// The cascade's reading for a length class, for diagnosis.
    #[doc(hidden)]
    pub fn read_line_class(&self, img: &RgbImage, class: f32) -> Result<String, OcrError> {
        self.read_line(img, class, false)
    }

    /// Cascade: short model first, escalate when the result nearly fills it;
    /// very long horizontal lines are read in two halves.
    /// `latin`: the line is known to be Latin text, see below.
    fn read_line(&self, img: &RgbImage, class: f32, latin: bool) -> Result<String, OcrError> {
        // The line's length in characters (Japanese characters are about square and
        // take some 80% of the line's thickness, Latin ones about half of it). A model
        // for shorter lines given a longer one may drop a stretch from its middle
        // instead of stopping at its limit: a result far shorter than that goes on to
        // the next model. (Characters without the spaces the models put after punctuation.)
        let (w, h) = img.dimensions();
        let squares = w.max(h) as f32 / (w.min(h).max(1) as f32 * 0.8);
        let dropped = |t: &str| (non_space(t) as f32) < squares * if latin_text(t) { 1.6 } else { 1.0 } * 0.7;
        // The detector's length class can call a short line long (a name set with wide
        // spacing, which the 100-character model read backwards): a line too short for
        // that class by its shape starts with the model for its length. Not a Latin line:
        // its characters are narrow, and one of 60 in the shape of 38 squares lost words
        // to the 50-character model. The detector's class is right about those.
        let mut class = class.round() as i32;
        if !latin {
            if squares < 22.0 {
                class = 3;
            } else if squares < 42.0 && class < 2 {
                class = 2;
            }
        }
        let n = non_space;
        // A model stops at its length in characters, spaces included: a Latin line
        // (many spaces) cut off at 50 has fewer than 45 others ("…on the caldera flo").
        let full = |t: &str, limit: usize| n(t) >= limit - 5 || t.chars().count() >= limit - 2;
        // A short reading that two models agree on is no dropped stretch (models drop
        // different stretches): the line is set with wide spacing.
        let mut rec30: Option<String> = None;
        if class == 3 {
            let t = self.read(&self.rec30, img)?;
            if !full(&t, 30) && !dropped(&t) {
                return Ok(t);
            }
            rec30 = Some(t);
        }
        let mut shorter_model: Option<String> = None;
        if class == 3 || class == 2 {
            let t = self.read(&self.rec50, img)?;
            if !full(&t, 50) && (!dropped(&t) || rec30.as_deref() == Some(t.as_str())) {
                return Ok(t);
            }
            shorter_model = Some(t);
        }
        let t = self.read(&self.rec100, img)?;
        if (n(&t) >= 98 || t.chars().count() >= 99) && h < w {
            let left = imageops::crop_imm(img, 0, 0, w / 2, h).to_image();
            let right = imageops::crop_imm(img, w / 2, 0, w - w / 2, h).to_image();
            return Ok(self.read(&self.rec100, &left)? + &self.read(&self.rec100, &right)?);
        }
        // The larger model can drop a stretch too: when it reads clearly less than the
        // 50-character model (asked now if it was not), that reading stands.
        let other = match shorter_model {
            Some(s) => Some(s),
            None if dropped(&t) => Some(self.read(&self.rec50, img)?),
            None => None,
        };
        if let Some(s) = other
            && n(&s) * 10 > n(&t) * 12
        {
            return Ok(s);
        }
        Ok(t)
    }
}

/// A horizontal line box cut at blank stretches longer than 2.5 times its height
/// (a word space is far narrower); the pieces are trimmed to their ink. Other boxes
/// come back as they are.
fn split_at_gaps(img: &RgbImage, b: [f32; 4]) -> Vec<[f32; 4]> {
    let (x0, y0) = (b[0].max(0.0) as u32, b[1].max(0.0) as u32);
    let (x1, y1) = ((b[2] as u32).min(img.width()), (b[3] as u32).min(img.height()));
    let h = y1.saturating_sub(y0);
    if x1 <= x0 || h < 4 || x1 - x0 < h * 6 {
        return vec![b];
    }
    let luma = |x: u32, y: u32| {
        let p = img.get_pixel(x, y);
        (p[0] as u32 * 3 + p[1] as u32 * 6 + p[2] as u32) / 10
    };
    let (mut lo, mut hi) = (255u32, 0u32);
    for y in y0..y1 {
        for x in x0..x1 {
            let v = luma(x, y);
            lo = lo.min(v);
            hi = hi.max(v);
        }
    }
    if hi < lo + 60 {
        return vec![b];
    }
    let threshold = (lo + hi) / 2;
    // (The middle rows only: a descender or a rule at the box edge is no ink of the line.)
    let (r0, r1) = (y0 + h / 6, y1 - h / 6);
    let ink: Vec<bool> = (x0..x1).map(|x| (r0..r1).any(|y| luma(x, y) < threshold)).collect();
    let min_gap = (h as f32 * 2.5) as usize;
    let mut pieces: Vec<(usize, usize)> = Vec::new();
    let mut start: Option<usize> = None;
    let mut last_ink = 0usize;
    for (i, &k) in ink.iter().enumerate() {
        if !k {
            continue;
        }
        match start {
            None => start = Some(i),
            Some(s) if i - last_ink > min_gap => {
                pieces.push((s, last_ink + 1));
                start = Some(i);
            }
            _ => {}
        }
        last_ink = i;
    }
    if let Some(s) = start {
        pieces.push((s, last_ink + 1));
    }
    // A single character beside such a blank is letter spacing ("謝　　　辞", "5. 考　　察",
    // a name), not another column, unless the blank is longer still (an equation's
    // number, a page number beside the running head).
    let single = |p: &(usize, usize)| (p.1 - p.0) as f32 <= h as f32 * 1.6;
    let mut joined: Vec<(usize, usize)> = Vec::new();
    let mut last_single = false;
    for p in pieces {
        let cur_single = single(&p);
        match joined.last_mut() {
            Some(l) if (p.0 - l.1) as f32 <= h as f32 * 6.0 && (last_single || cur_single) => l.1 = p.1,
            _ => joined.push(p),
        }
        last_single = cur_single;
    }
    let pieces = joined;
    // (Too small a piece is a speck, kept with its neighbour by not splitting.)
    if pieces.len() < 2 || pieces.iter().any(|&(a, e)| (e - a) < h as usize / 2) {
        return vec![b];
    }
    let pad = (h / 6) as usize;
    pieces.iter().map(|&(a, e)| [(x0 as usize + a.saturating_sub(pad)) as f32, b[1], (x0 as usize + e + pad).min(x1 as usize) as f32, b[3]]).collect()
}

/// A reading without the ASCII spaces beside "、" and "。", which the recognizers put
/// there for the blank half of the character (NDLOCR-Lite 2 drops them as well). Not
/// done before the cascade is through: a model's limit counts them.
fn without_spaces_at_stops(t: &str) -> String {
    let mut out = String::with_capacity(t.len());
    for c in t.chars() {
        if matches!(c, '、' | '。') {
            out.truncate(out.trim_end_matches(' ').len());
        }
        if c != ' ' || !out.ends_with(['、', '。']) {
            out.push(c);
        }
    }
    out
}

fn non_space(t: &str) -> usize {
    t.chars().filter(|c| !c.is_whitespace()).count()
}

/// Mostly Latin letters, digits and ASCII punctuation (an English line).
/// Whether a reading in a figure is text: two letters or digits, or one that is not
/// ASCII (a kanji), and no stuck repetition. Rules, arrows and dots read as dashes
/// and stray letters.
fn figure_text(t: &str) -> bool {
    let mut alnum = t.chars().filter(|c| c.is_alphanumeric());
    let ok = match (alnum.next(), alnum.next()) {
        (Some(_), Some(_)) => true,
        (Some(c), None) => !c.is_ascii(),
        _ => false,
    };
    ok && !degenerate(t)
}

/// At least three different letters or digits: a reading that could be text.
fn wordlike(t: &str) -> bool {
    let mut seen: Vec<char> = Vec::new();
    for c in t.chars().filter(|c| c.is_alphanumeric()) {
        if !seen.contains(&c) {
            seen.push(c);
            if seen.len() >= 3 {
                return true;
            }
        }
    }
    false
}

fn latin_text(t: &str) -> bool {
    let (mut ascii, mut other, mut letters) = (0usize, 0usize, 0usize);
    for c in t.chars().filter(|c| !c.is_whitespace()) {
        if c.is_ascii() {
            ascii += 1;
            letters += c.is_ascii_alphabetic() as usize;
        } else {
            other += 1;
        }
    }
    letters >= 4 && ascii >= (ascii + other) * 7 / 10
}

/// A reading in which the recognizer got stuck on one character or word: a run
/// that print does not have ("16,00000m", "GaK-55555", "路路路路", "The The The").
/// The model tends to stop early after one, losing the rest of the line.
pub(crate) fn degenerate(t: &str) -> bool {
    degeneracy(t) > 0
}

/// How far a reading is stuck: characters in runs beyond what print has, and
/// repeated words (0 for a clean reading).
fn degeneracy(t: &str) -> usize {
    let mut excess = 0;
    let chars: Vec<char> = t.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let mut j = i + 1;
        while j < chars.len() && chars[j] == c {
            j += 1;
        }
        let run = j - i;
        let limit = match c {
            // Leaders, rules, dashes, boxes for unreadable characters.
            '.' | '…' | '‥' | '・' | '-' | '—' | '―' | '─' | '－' | '=' | '_' | '*' | '□' | '■' | 'ー' | '〃' | ' ' | '　' => usize::MAX,
            // (1:1000000)
            '0' => 7,
            c if ('\u{4E00}'..='\u{9FFF}').contains(&c) => 3,
            c if ('\u{3040}'..='\u{30FF}').contains(&c) => 4,
            _ => 5,
        };
        if run >= limit {
            excess += run + 1 - limit;
        }
        // Thousands are grouped by three digits: "16,0000m" (not "1960,1961").
        if c == ',' && i > 0 && chars[i - 1].is_ascii_digit() && run == 1 {
            let digits = chars[j..].iter().take_while(|d| d.is_ascii_digit()).count();
            if digits >= 4 && chars[j..j + digits].iter().all(|&d| d == '0') {
                excess += digits - 3;
            }
        }
        i = j;
    }
    // One word three times running.
    let words: Vec<&str> = t.split_whitespace().collect();
    excess + words.windows(3).filter(|w| w[0] == w[1] && w[1] == w[2] && w[0].chars().filter(|c| c.is_alphabetic()).count() >= 2).count()
}

/// Of several readings of one line, the least stuck, and among those the one
/// closest to all the others (a reading that dropped or repeated a stretch
/// differs from the rest there); ties go to the longer one.
fn consensus(cands: Vec<String>) -> String {
    let least = cands.iter().map(|t| degeneracy(t)).min().unwrap_or(0);
    let cands: Vec<String> = cands.into_iter().filter(|t| degeneracy(t) == least).collect();
    let chars: Vec<Vec<char>> = cands.iter().map(|t| t.chars().filter(|c| !c.is_whitespace()).collect()).collect();
    let cost = |i: usize| -> usize { (0..chars.len()).filter(|&j| j != i).map(|j| edit_distance(&chars[i], &chars[j])).sum() };
    let best = (0..cands.len()).min_by_key(|&i| (cost(i), usize::MAX - chars[i].len())).unwrap_or(0);
    cands.into_iter().nth(best).unwrap_or_default()
}

fn edit_distance(a: &[char], b: &[char]) -> usize {
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            cur[j + 1] = (prev[j] + (ca != cb) as usize).min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// Bilinear resize matching OpenCV's `INTER_LINEAR` (half-pixel centres, no
/// anti-aliasing when shrinking), which the recognizers were trained with.
/// Returns interleaved RGB as f32.
fn resize_bilinear_cv(img: &RgbImage, w: u32, h: u32) -> Vec<f32> {
    let (sw, sh) = img.dimensions();
    let (fx, fy) = (sw as f32 / w as f32, sh as f32 / h as f32);
    let src = img.as_raw();
    let px = |x: u32, y: u32, c: usize| src[((y * sw + x) * 3) as usize + c] as f32;
    let mut out = vec![0f32; (w * h * 3) as usize];
    for y in 0..h {
        let sy = ((y as f32 + 0.5) * fy - 0.5).max(0.0);
        let y0 = (sy.floor() as u32).min(sh - 1);
        let y1 = (y0 + 1).min(sh - 1);
        let wy = sy - y0 as f32;
        for x in 0..w {
            let sx = ((x as f32 + 0.5) * fx - 0.5).max(0.0);
            let x0 = (sx.floor() as u32).min(sw - 1);
            let x1 = (x0 + 1).min(sw - 1);
            let wx = sx - x0 as f32;
            for c in 0..3 {
                let top = px(x0, y0, c) * (1.0 - wx) + px(x1, y0, c) * wx;
                let bot = px(x0, y1, c) * (1.0 - wx) + px(x1, y1, c) * wx;
                // OpenCV rounds to u8 before the model sees the image.
                out[((y * w + x) * 3) as usize + c] = (top * (1.0 - wy) + bot * wy).round();
            }
        }
    }
    out
}

/// Intersection over the smaller box: catches both duplicates and a short
/// candidate nested inside a longer one.
/// The middle stretch of a line box, at most `squares` times its thickness long.
fn middle_of(img: &RgbImage, b: &[f32; 4], squares: f32) -> Option<RgbImage> {
    let (x0, y0) = (b[0].max(0.0), b[1].max(0.0));
    let (x1, y1) = (b[2].min(img.width() as f32), b[3].min(img.height() as f32));
    let (w, h) = (x1 - x0, y1 - y0);
    if w < 2.0 || h < 2.0 {
        return None;
    }
    let (cx, cy, cw, ch) = if h > w {
        let len = h.min(w * squares);
        (x0, y0 + (h - len) / 2.0, w, len)
    } else {
        let len = w.min(h * squares);
        (x0 + (w - len) / 2.0, y0, len, h)
    };
    Some(imageops::crop_imm(img, cx as u32, cy as u32, cw as u32, ch as u32).to_image())
}

fn overlap(a: &[f32; 4], b: &[f32; 4]) -> f32 {
    let w = (a[2].min(b[2]) - a[0].max(b[0])).max(0.0);
    let h = (a[3].min(b[3]) - a[1].max(b[1])).max(0.0);
    let area = |r: &[f32; 4]| ((r[2] - r[0]) * (r[3] - r[1])).max(1e-3);
    w * h / area(a).min(area(b))
}

/// For each region the largest text block that holds it (90% of its area), or itself.
fn outer_blocks(regions: &[OcrRegion]) -> Vec<usize> {
    let area = |r: &[f32; 4]| (r[2] - r[0]) * (r[3] - r[1]);
    let common = |a: &[f32; 4], b: &[f32; 4]| (a[2].min(b[2]) - a[0].max(b[0])).max(0.0) * (a[3].min(b[3]) - a[1].max(b[1])).max(0.0);
    (0..regions.len())
        .map(|i| {
            let r = &regions[i];
            if r.kind != RegionKind::TextBlock {
                return i;
            }
            (0..regions.len())
                .filter(|&j| regions[j].kind == RegionKind::TextBlock && area(&regions[j].bbox) > area(&r.bbox) && common(&regions[j].bbox, &r.bbox) >= area(&r.bbox) * 0.9)
                .max_by(|&j, &k| area(&regions[j].bbox).total_cmp(&area(&regions[k].bbox)))
                .unwrap_or(i)
        })
        .collect()
}

impl OcrEngine for NdlOcr {
    fn name(&self) -> &str {
        ENGINE
    }

    fn recognize(&self, img: &RgbImage) -> Result<OcrPage, OcrError> {
        self.recognize_detailed(img, None)
    }

    /// The page is first set upright when its text is turned ([`NdlOcr::page_turn`]);
    /// the boxes come back on the page as it lies.
    fn recognize_detailed(&self, img: &RgbImage, detail: Option<&RgbImage>) -> Result<OcrPage, OcrError> {
        let dets = self.detect(img)?;
        let turn = self.page_turn(img, &dets)?;
        if turn == 0 {
            return self.read_page(img, detail, dets);
        }
        let turned = |i: &RgbImage| match turn {
            90 => imageops::rotate90(i),
            180 => imageops::rotate180(i),
            _ => imageops::rotate270(i),
        };
        let (upright, fine) = (turned(img), detail.map(turned));
        let upright_dets = self.detect(&upright)?;
        let mut page = self.read_page(&upright, fine.as_ref(), upright_dets)?.unturned(turn, img.width(), img.height());
        if turn == 180 {
            return Ok(page);
        }
        // Lines set upright on the page beside the turned text (the running head over a
        // table printed sideways): the detector misses them on the turned page. Long
        // lines of the page as it lies that no line read turned covers are read as
        // they lie: the running head first, lines in the lower half last. (A box that
        // crosses any turned line is a row across the turned text, not such a line.)
        let crosses = |a: &[f32; 4], b: &[f32; 4]| a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3];
        let missed: Vec<(Class, [f32; 4], f32, f32)> = dets
            .into_iter()
            .filter(|(c, b, _, _)| matches!(c, Class::Line(_)) && b[2] - b[0] >= (b[3] - b[1]) * 2.0 && !page.lines.iter().any(|l| crosses(&l.bbox, b)))
            .collect();
        if !missed.is_empty() {
            let half = img.height() as f32 / 2.0;
            let (top, bottom): (Vec<OcrLine>, Vec<OcrLine>) = self.read_page(img, detail, missed)?.lines.into_iter().filter(|l| !l.text.trim().is_empty()).partition(|l| l.bbox[1] + l.bbox[3] < half * 2.0);
            let turned_lines = std::mem::take(&mut page.lines);
            page.lines = top.into_iter().chain(turned_lines).chain(bottom).collect();
        }
        Ok(page)
    }
}

impl NdlOcr {
    /// The page read as it lies; `dets` are its detections.
    fn read_page(&self, img: &RgbImage, detail: Option<&RgbImage>, dets: Vec<(Class, [f32; 4], f32, f32)>) -> Result<OcrPage, OcrError> {
        let mut regions: Vec<OcrRegion> = Vec::new();
        let mut raw_lines: Vec<([f32; 4], LineKind, f32, f32)> = Vec::new();
        for (cls, bb, conf, count) in dets {
            match cls {
                Class::Region(kind) => regions.push(OcrRegion { bbox: bb, kind, conf }),
                Class::Line(kind) => raw_lines.push((bb, kind, conf, count)),
            }
        }
        // The detector returns overlapping candidates; keep the most confident line,
        // unless a less confident one is the whole line that it is part of: the same
        // thickness, longer, holding it (and any other parts kept). Keeping the
        // confident part lost the rest of the line, a clause or a sentence.
        raw_lines.sort_by(|a, b| b.2.total_cmp(&a.2));
        let area = |r: &[f32; 4]| ((r[2] - r[0]) * (r[3] - r[1])).max(1e-3);
        let mut kept: Vec<([f32; 4], LineKind, f32, f32)> = Vec::with_capacity(raw_lines.len());
        for l in raw_lines {
            let over: Vec<usize> = (0..kept.len()).filter(|&i| overlap(&kept[i].0, &l.0) > 0.4).collect();
            if over.is_empty() {
                kept.push(l);
                continue;
            }
            let b = l.0;
            let vertical = b[3] - b[1] > b[2] - b[0];
            let thickness = |r: &[f32; 4]| if vertical { r[2] - r[0] } else { r[3] - r[1] };
            let whole = over.iter().all(|&i| {
                let k = &kept[i].0;
                let inside = ((k[2].min(b[2]) - k[0].max(b[0])).max(0.0) * (k[3].min(b[3]) - k[1].max(b[1])).max(0.0)) / area(k);
                inside > 0.7 && thickness(&b) <= thickness(k) * 1.3 && area(&b) > area(k) * 1.3
            });
            if whole {
                for &i in over.iter().rev() {
                    kept.remove(i);
                }
                kept.push(l);
            }
        }
        // A detected line can run across the gutter between two columns ("I. はじめに"
        // beside "II. 海底噴火との遭遇"): read as one, it drops characters (the
        // numerals) and mixes the columns. It is cut where it holds a blank stretch
        // several times its height.
        let vertical_count = kept.iter().filter(|l| l.0[3] - l.0[1] > l.0[2] - l.0[0]).count();
        let vertical = vertical_count * 2 > kept.len();
        let found: Vec<[f32; 4]> = kept.iter().map(|l| l.0).collect();
        for (bb, conf, count) in self.lines_in_figures(img, &regions, &found, vertical)? {
            kept.push((bb, LineKind::InFigure, conf, count));
        }
        let raw_lines: Vec<([f32; 4], LineKind, f32, f32)> = kept.into_iter().flat_map(|l| split_at_gaps(img, l.0).into_iter().map(move |b| (b, l.1, l.2, l.3))).collect();

        // Group lines into text blocks (by line center).
        let blocks: Vec<usize> = regions.iter().enumerate().filter(|(_, r)| r.kind == RegionKind::TextBlock).map(|(i, _)| i).collect();
        let in_block = |b: &[f32; 4]| -> Option<usize> {
            let (cx, cy) = ((b[0] + b[2]) * 0.5, (b[1] + b[3]) * 0.5);
            blocks.iter().copied().filter(|&i| {
                let r = regions[i].bbox;
                cx >= r[0] && cx <= r[2] && cy >= r[1] && cy <= r[3]
            }).min_by(|&a, &b| {
                let area = |r: [f32; 4]| (r[2] - r[0]) * (r[3] - r[1]);
                area(regions[a].bbox).total_cmp(&area(regions[b].bbox))
            })
        };
        let line_block: Vec<Option<usize>> = raw_lines.iter().map(|l| if l.1 == LineKind::InFigure { None } else { in_block(&l.0) }).collect();
        // A block inside a larger one (a heading in its section: the detector often gives
        // both) is ordered line by line with the larger one, unless their lines lie side by
        // side (columns). Ordered as a box of its own, overlapping the other, it came
        // behind all of it. (NDLOCR-Lite 2 drops such a block; here it still parts the
        // heading from the text.)
        let outer = outer_blocks(&regions);
        let beside = |a: &[f32; 4], b: &[f32; 4]| {
            let (s, e) = if vertical { (0, 2) } else { (1, 3) };
            a[e].min(b[e]) - a[s].max(b[s]) > (a[e] - a[s]).min(b[e] - b[s]) * 0.5
        };
        let mut unit: Vec<usize> = (0..regions.len()).collect();
        for bi in (0..regions.len()).filter(|&bi| outer[bi] != bi) {
            let columns = raw_lines.iter().zip(&line_block).filter(|(_, b)| **b == Some(bi)).any(|(l, _)| {
                raw_lines.iter().zip(&line_block).any(|(m, b)| b.is_some_and(|b| b != bi && outer[b] == outer[bi]) && beside(&l.0, &m.0))
            });
            if !columns {
                unit[bi] = outer[bi];
            }
        }
        // Units for ordering: each text block with its lines, and lone lines.
        let mut groups: Vec<([f32; 4], Vec<usize>)> = Vec::new();
        let mut block_group: std::collections::HashMap<usize, usize> = Default::default();
        for (li, l) in raw_lines.iter().enumerate().filter(|(_, l)| l.1 != LineKind::InFigure) {
            match line_block[li].map(|b| unit[b]) {
                Some(bi) => {
                    let gi = *block_group.entry(bi).or_insert_with(|| {
                        groups.push((regions[bi].bbox, Vec::new()));
                        groups.len() - 1
                    });
                    groups[gi].1.push(li);
                }
                None => groups.push((l.0, vec![li])),
            }
        }
        let rects: Vec<[f32; 4]> = groups.iter().map(|g| g.0).collect();
        let gap = (img.width().max(img.height()) as f32 * 0.004).max(2.0);
        let mut ordered_lines = Vec::with_capacity(raw_lines.len());
        for gi in order::order(&rects, vertical, gap) {
            let mut ls = groups[gi].1.clone();
            if vertical {
                ls.sort_by(|&a, &b| raw_lines[b].0[2].total_cmp(&raw_lines[a].0[2]));
            } else {
                ls.sort_by(|&a, &b| raw_lines[a].0[1].total_cmp(&raw_lines[b].0[1]));
            }
            ordered_lines.extend(ls);
        }
        // Text in figures after the running text, whose order it leaves as it was.
        let fig: Vec<usize> = (0..raw_lines.len()).filter(|&li| raw_lines[li].1 == LineKind::InFigure).collect();
        let fig_rects: Vec<[f32; 4]> = fig.iter().map(|&li| raw_lines[li].0).collect();
        ordered_lines.extend(order::order(&fig_rects, vertical, gap).into_iter().map(|i| fig[i]));

        let mut lines = Vec::with_capacity(ordered_lines.len());
        for li in ordered_lines {
            let (bb, kind, conf, count) = raw_lines[li];
            let x0 = bb[0] as u32;
            let y0 = bb[1] as u32;
            let x1 = (bb[2] as u32).min(img.width());
            let y1 = (bb[3] as u32).min(img.height());
            if x1 <= x0 || y1 <= y0 {
                continue;
            }
            let crop = imageops::crop_imm(img, x0, y0, x1 - x0, y1 - y0).to_image();
            let mut text = self.read_line(&crop, count, false)?;
            let vertical_line = bb[3] - bb[1] > bb[2] - bb[0];
            // The recognizers are unsteady on some lines: a box a pixel or two off reads
            // differently, dropping or repeating words ("found near the the deposit",
            // "16,00000m. Scov-"), each time in another place. Such lines are read again
            // from slightly different crops, and the reading closest to the others stands.
            // Latin letters are a few pixels high at the page's resolution: their other
            // crops come from the page at a higher resolution, which reads them better.
            // (Japanese reads worse from it: its strokes alias when shrunk to the models'
            // height.)
            let latin = !vertical_line && latin_text(&text);
            if latin || degenerate(&text) {
                let mut cands = vec![std::mem::take(&mut text)];
                let fine = detail.filter(|_| !vertical_line).map(|d| (d, d.width() as f32 / img.width() as f32));
                // Crops: from the page or its finer rendering, grown across and along the
                // line by some pixels of the page.
                let crops: &[(bool, f32, f32)] = if fine.is_some() {
                    &[(true, 0.0, 0.0), (true, 2.0, 0.0)]
                } else {
                    &[(false, 2.0, 0.0), (false, 3.0, 3.0), (false, 0.0, 2.0)]
                };
                for &(use_fine, across, along) in crops {
                    let (gx, gy) = if vertical_line { (across, along) } else { (along, across) };
                    let (src, s) = match fine {
                        Some((d, s)) if use_fine => (d, s),
                        _ => (img, 1.0),
                    };
                    let cx0 = ((bb[0] - gx) * s).max(0.0) as u32;
                    let cy0 = ((bb[1] - gy) * s).max(0.0) as u32;
                    let cx1 = (((bb[2] + gx) * s) as u32).min(src.width());
                    let cy1 = (((bb[3] + gy) * s) as u32).min(src.height());
                    if cx1 > cx0 && cy1 > cy0 {
                        cands.push(self.read_line(&imageops::crop_imm(src, cx0, cy0, cx1 - cx0, cy1 - cy0).to_image(), count, latin)?);
                    }
                }
                text = consensus(cands);
            }
            text = without_spaces_at_stops(&text);
            // `STRATA_OCR_DEBUG`: each line with its length class and every model's reading.
            if std::env::var("STRATA_OCR_DEBUG").is_ok() {
                let each = self.read_with_each(&crop)?;
                eprintln!("[{x0},{y0},{x1},{y1}] class={count:.0} -> {text}\n   30: {}\n   50: {}\n  100: {}", each[0], each[1], each[2]);
            }
            if text.is_empty() || (kind == LineKind::InFigure && !figure_text(&text)) {
                continue;
            }
            lines.push(OcrLine { bbox: bb, text, vertical: vertical_line, kind, conf, block: line_block[li], turn: 0 });
        }
        Ok(OcrPage { width: img.width(), height: img.height(), lines, regions, vertical, turn: 0 })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stuck_readings() {
        assert!(degenerate("and TOGASHI, S. (198666666666666 of Izu-Oshima Volcano."));
        assert!(degenerate("rose up to a height of 16,0000m. Scov-"));
        assert!(degenerate("屈斜路路路路路路路釧斜路"));
        assert!(degenerate("and The The The Ball"));
        assert!(!degenerate("NAKAMURA(1960,1961)らによっ"));
        assert!(!degenerate("Turbidites……………………………………11"));
        assert!(!degenerate("1:1000000 の地形図"));
        assert!(!degenerate("LBI and III lavas"));
    }

    #[test]
    fn consensus_prefers_agreement() {
        let c = consensus(vec![
            "found near the the deposit.".into(),
            "found near the top of the deposit.".into(),
            "found near the top of the deposit".into(),
        ]);
        assert_eq!(c, "found near the top of the deposit.");
        assert_eq!(consensus(vec!["16,00000m. Scov-".into(), "16,000m. Scoriaceous".into()]), "16,000m. Scoriaceous");
    }

    #[test]
    fn gaps_between_columns_not_letters() {
        // Characters of 20 pixels (with their side bearing, 24) on a line box of 24.
        let line = |chars: &[u32]| {
            let mut img = RgbImage::from_pixel(1000, 24, image::Rgb([255, 255, 255]));
            for &x in chars {
                for (dx, y) in (0..20).flat_map(|dx| (2..22).map(move |y| (dx, y))) {
                    img.put_pixel(x + dx, y, image::Rgb([0, 0, 0]));
                }
            }
            split_at_gaps(&img, [0.0, 0.0, 1000.0, 24.0]).len()
        };
        // "謝　　　辞", "5. 考　　察", a name set over the line.
        assert_eq!(line(&[100, 240]), 1);
        assert_eq!(line(&[100, 124, 148, 240]), 1);
        assert_eq!(line(&[100, 220, 244, 360, 480]), 1);
        // Two headings side by side, a page number far from the running head.
        assert_eq!(line(&[100, 124, 148, 172, 300, 324, 348, 372]), 2);
        assert_eq!(line(&[20, 600, 624, 648, 672]), 2);
    }

    #[test]
    fn nested_regions() {
        let r = |bbox, kind| OcrRegion { bbox, kind, conf: 0.5 };
        // (Vertical writing on one page: the block of the page, and one around its first line.)
        let outer = outer_blocks(&[
            r([485.0, 19.0, 545.0, 357.0], RegionKind::TextBlock),
            r([16.0, 10.0, 545.0, 791.0], RegionKind::TextBlock),
            r([100.0, 100.0, 200.0, 200.0], RegionKind::Figure),
            r([500.0, 700.0, 700.0, 900.0], RegionKind::TextBlock),
        ]);
        assert_eq!(outer, vec![1, 1, 2, 3]);
    }

    #[test]
    fn spaces_at_stops() {
        assert_eq!(without_spaces_at_stops("噴火 、 降灰。  また 、"), "噴火、降灰。また、");
        assert_eq!(without_spaces_at_stops("Fig. 1, 2 と 3"), "Fig. 1, 2 と 3");
    }

    #[test]
    fn latin_lines() {
        assert!(latin_text("Geol. Surv. Japan, vol. 38(11), p. 609-630."));
        assert!(!latin_text("1986年伊豆大島噴火は,若干の前兆的現象に続いて,"));
    }

    #[test]
    fn readings_that_could_be_text() {
        assert!(wordlike("Table 1") && wordlike("噴火は") && wordlike("1986"));
        assert!(!wordlike("・・・・・・・・") && !wordlike("------") && !wordlike("1111 0000") && !wordlike(""));
    }
}
