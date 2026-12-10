//! Running Stockmark-OCR in llama.cpp (GGUF and its vision projector, through mtmd).

use std::ffi::CString;
use std::num::NonZeroU32;
use std::sync::OnceLock;
use std::time::Instant;

use llama_cpp_2::context::params::LlamaContextParams;
use llama_cpp_2::llama_backend::LlamaBackend;
use llama_cpp_2::llama_batch::LlamaBatch;
use llama_cpp_2::model::LlamaModel;
use llama_cpp_2::model::params::LlamaModelParams;
use llama_cpp_2::mtmd::{MtmdBitmap, MtmdContext, MtmdContextParams, MtmdInputText, mtmd_default_marker};
use llama_cpp_2::sampling::LlamaSampler;
use llama_cpp_2::token::LlamaToken;
use llama_cpp_2::{LlamaBackendDevice, LlamaBackendDeviceType, list_llama_ggml_backend_devices};
use parking_lot::Mutex;

use super::{MMPROJ_FILE, MODEL_FILE, Reading, Scores, parse_scored, read_page};
use crate::models::ModelSet;
use crate::ndl::NdlOcr;
use crate::{Device, OcrEngine, OcrError, OcrPage};

/// The lower end of the model's training resolution (see [`super::MAX_PIXELS`]).
const MIN_PIXELS: f64 = 2_500_000.0;
const FACTOR: f64 = 32.0;
/// Room for the image (up to 4,096 tokens) and the longest output.
const CONTEXT: u32 = 16_384;
const MAX_NEW: usize = 8_192;

/// Width and height of the image the model reads: sides multiples of 32 and the area in
/// the training band, as the original processor resizes.
fn smart_resize(w: u32, h: u32, max_pixels: f64) -> (u32, u32) {
    let (w, h) = (w as f64, h as f64);
    let min_pixels = MIN_PIXELS.min(max_pixels);
    let mut hb = (h / FACTOR).round_ties_even() * FACTOR;
    let mut wb = (w / FACTOR).round_ties_even() * FACTOR;
    if hb * wb > max_pixels {
        let beta = (h * w / max_pixels).sqrt();
        hb = FACTOR.max((h / beta / FACTOR).floor() * FACTOR);
        wb = FACTOR.max((w / beta / FACTOR).floor() * FACTOR);
    } else if hb * wb < min_pixels {
        let beta = (min_pixels / (h * w)).sqrt();
        hb = (h * beta / FACTOR).ceil() * FACTOR;
        wb = (w * beta / FACTOR).ceil() * FACTOR;
    }
    (wb as u32, hb as u32)
}

/// The output ends in a short cycle repeated many times: the model is looping.
fn looping(t: &[LlamaToken]) -> bool {
    let n = t.len();
    (1..=48).any(|p| {
        let win = (4 * p).max(96);
        n >= win + p && (n - win..n).all(|i| t[i] == t[i - p])
    })
}

/// The llama.cpp libraries next to the program. StrataPDF.exe loads them on first use
/// (delay-loaded), so their absence is an error here rather than a crash there.
const LIBRARIES: [&str; 4] = ["llama.dll", "mtmd.dll", "ggml.dll", "ggml-base.dll"];

/// The llama.cpp backend of the process. Its GPU and CPU modules live next to the
/// program in `ggml-backends` (installed) or in the build output; a missing GPU module
/// leaves the CPU.
fn backend() -> Result<&'static LlamaBackend, OcrError> {
    static B: OnceLock<Result<LlamaBackend, String>> = OnceLock::new();
    B.get_or_init(|| {
        let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf()));
        if cfg!(windows)
            && let Some(d) = &exe_dir
            && let Some(missing) = LIBRARIES.iter().find(|f| !d.join(f).is_file())
        {
            return Err(format!("{missing} is missing next to the program ({}); reinstall StrataPDF", d.display()));
        }
        // llama.cpp, the vision encoder and ggml log to stderr; quiet unless asked for
        // (before the backends load: they log the devices they find).
        if std::env::var_os("STRATA_LLAMA_LOG").is_none() {
            llama_cpp_2::send_logs_to_tracing(llama_cpp_2::LogOptions::default().with_logs_enabled(false));
        }
        match exe_dir.map(|d| d.join("ggml-backends")).filter(|d| d.is_dir()) {
            Some(d) => llama_cpp_2::llama_backend::load_backends_from_path(&d),
            None => llama_cpp_2::llama_backend::load_backends(),
        }
        LlamaBackend::init().map_err(|e| e.to_string())
    })
    .as_ref()
    .map_err(|e| OcrError::Inference(format!("llama.cpp: {e}")))
}

/// The GPU to run on: a discrete one with the most memory, else an integrated one. The
/// vision encoder takes the same (mtmd prefers a discrete GPU too); spreading the model
/// over both kinds is slower than the discrete one alone.
fn pick_gpu() -> Option<LlamaBackendDevice> {
    let devices = list_llama_ggml_backend_devices();
    let best = |t: LlamaBackendDeviceType| devices.iter().filter(|d| d.device_type == t).max_by_key(|d| d.memory_total).cloned();
    best(LlamaBackendDeviceType::Gpu).or_else(|| best(LlamaBackendDeviceType::IntegratedGpu))
}

/// Threads for the CPU: one per core (half the logical processors), at most 16.
fn cpu_threads() -> i32 {
    let logical = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    (logical / 2).clamp(1, 16) as i32
}

pub struct StockmarkOcr {
    ndl: NdlOcr,
    model: LlamaModel,
    /// The vision encoder; one page at a time.
    mtmd: Mutex<MtmdContext>,
    threads: i32,
    device: String,
}

impl StockmarkOcr {
    /// Load Stockmark-OCR (`set`) and NDLOCR-Lite (`ndl_set`). With [`Device::Gpu`] the
    /// model runs on a GPU through Vulkan where one is found, otherwise on the CPU.
    pub fn load(set: &ModelSet, ndl_set: &ModelSet, device: Device) -> Result<StockmarkOcr, OcrError> {
        let ndl = NdlOcr::load(ndl_set, device)?;
        let be = backend()?;
        let model_path = set.path(MODEL_FILE);
        let mmproj_path = set.path(MMPROJ_FILE);
        let mmproj = mmproj_path.to_str().ok_or_else(|| OcrError::Inference("model path is not Unicode".into()))?;
        let threads = cpu_threads();
        let gpu = if device == Device::Gpu { pick_gpu() } else { None };
        let load = |gpu: Option<&LlamaBackendDevice>| -> Result<(LlamaModel, MtmdContext), String> {
            let mut params = LlamaModelParams::default().with_n_gpu_layers(if gpu.is_some() { 1000 } else { 0 });
            if let Some(d) = gpu {
                params = params.with_devices(&[d.index]).map_err(|e| e.to_string())?;
            }
            let model = LlamaModel::load_from_file(be, &model_path, &params).map_err(|e| e.to_string())?;
            let mparams = MtmdContextParams {
                use_gpu: gpu.is_some(),
                print_timings: false,
                n_threads: threads,
                media_marker: CString::new(mtmd_default_marker()).map_err(|e| e.to_string())?,
                // The page's ~3,500 tokens; llama.cpp's default cap for Qwen-VL is 2,116.
                image_min_tokens: 1024,
                image_max_tokens: 4096,
            };
            let mtmd = MtmdContext::init_from_file(mmproj, &model, &mparams).map_err(|e| e.to_string())?;
            Ok((model, mtmd))
        };
        // (A GPU without room for the model: the CPU.)
        let (model, mtmd, device) = match gpu.as_ref().map(|d| (d, load(Some(d)))) {
            Some((d, Ok((m, x)))) => (m, x, format!("{} ({})", d.description, d.backend)),
            Some((d, Err(e))) => {
                log::warn!("Stockmark-OCR on {}: {e}; using the CPU", d.description);
                let (m, x) = load(None).map_err(OcrError::Inference)?;
                (m, x, "CPU".to_string())
            }
            None => {
                let (m, x) = load(None).map_err(OcrError::Inference)?;
                (m, x, "CPU".to_string())
            }
        };
        log::info!("Stockmark-OCR runs on {device}");
        Ok(StockmarkOcr { ndl, model, mtmd: Mutex::new(mtmd), threads, device })
    }

    /// Where the model runs ("NVIDIA GeForce … (Vulkan)", "CPU").
    pub fn device(&self) -> &str {
        &self.device
    }

    /// Read `img` (resized to at most `max_pixels`) into blocks with boxes in a `width` ×
    /// `height` image.
    fn read(&self, img: &image::RgbImage, max_pixels: f64, width: f32, height: f32) -> Result<Reading, OcrError> {
        let err = |e: &dyn std::fmt::Display| OcrError::Inference(e.to_string());
        let t0 = Instant::now();
        let (w, h) = smart_resize(img.width(), img.height(), max_pixels);
        let resized = image::imageops::resize(img, w, h, image::imageops::FilterType::Lanczos3);
        let bitmap = MtmdBitmap::from_image_data(w, h, resized.as_raw()).map_err(|e| err(&e))?;
        let mut mtmd = self.mtmd.lock();
        let be = backend()?;
        let cp = LlamaContextParams::default()
            .with_n_ctx(NonZeroU32::new(CONTEXT))
            .with_n_batch(2048)
            .with_n_ubatch(512)
            .with_n_threads(self.threads)
            .with_n_threads_batch(self.threads);
        let mut ctx = self.model.new_context(be, cp).map_err(|e| err(&e))?;
        let prompt = format!("<|im_start|>user\n{}STMK OCR<|im_end|>\n<|im_start|>assistant\n<think>\n\n</think>\n\n", mtmd_default_marker());
        let chunks = mtmd.tokenize(MtmdInputText { text: prompt, add_special: false, parse_special: true }, &[&bitmap]).map_err(|e| err(&e))?;
        let mut n_past = chunks.eval_chunks(&mut mtmd, &mut ctx, 0, 0, 2048, true).map_err(|e| err(&e))?;
        let vocab = self.model.vocab();
        let mut sampler = LlamaSampler::greedy();
        let mut batch = LlamaBatch::new(1, 1);
        let mut tokens: Vec<LlamaToken> = Vec::new();
        let mut bytes: Vec<u8> = Vec::new();
        let mut scores = Scores::default();
        let mut alt_piece: Vec<u8> = Vec::new();
        let (mut complete, mut looped) = (false, false);
        while tokens.len() < MAX_NEW {
            let tok = sampler.sample(&ctx, -1);
            sampler.accept(tok);
            if vocab.is_eog(tok) {
                complete = true;
                break;
            }
            // How sure the model was: the margin of the token's logit over the runner-up's.
            let (margin, alt) = runner_up(ctx.get_logits_ith(-1), tok.0 as usize);
            alt_piece.clear();
            vocab.token_to_piece_into(LlamaToken(alt as i32), &mut alt_piece, false, None);
            scores.margin.push(margin);
            scores.alt.push(String::from_utf8_lossy(&alt_piece).into_owned());
            tokens.push(tok);
            let before = bytes.len();
            vocab.token_to_piece_into(tok, &mut bytes, false, None);
            scores.byte_token.resize(bytes.len().max(before), (tokens.len() - 1) as u32);
            if tokens.len().is_multiple_of(16) && looping(&tokens) {
                looped = true;
                break;
            }
            batch.clear();
            batch.add(tok, n_past, &[0], true).map_err(|e| err(&e))?;
            n_past += 1;
            ctx.decode(&mut batch).map_err(|e| err(&e))?;
        }
        let raw = String::from_utf8_lossy(&bytes);
        // (Bytes that are not UTF-8 move the text against the scores.)
        let scored = matches!(raw, std::borrow::Cow::Borrowed(_)).then_some(&scores);
        let blocks = parse_scored(&raw, scored, width, height);
        log::debug!(
            "Stockmark-OCR: {w}x{h}, {} tokens in {:.1} s, {} blocks{}{}",
            tokens.len(),
            t0.elapsed().as_secs_f64(),
            blocks.len(),
            if complete { "" } else { ", cut off" },
            if looped { ", looping" } else { "" }
        );
        Ok(Reading { blocks, complete, looped })
    }
}

/// The logit margin of token `tok` over the best other token, and that token.
fn runner_up(logits: &[f32], tok: usize) -> (f32, usize) {
    let (mut best, mut at) = (f32::NEG_INFINITY, 0);
    for (i, &l) in logits.iter().enumerate() {
        if i != tok && l > best {
            best = l;
            at = i;
        }
    }
    (logits.get(tok).map_or(0.0, |&l| l - best), at)
}

impl OcrEngine for StockmarkOcr {
    fn name(&self) -> &str {
        super::ENGINE
    }

    fn recognize(&self, img: &image::RgbImage) -> Result<OcrPage, OcrError> {
        self.recognize_detailed(img, None)
    }

    fn recognize_detailed(&self, img: &image::RgbImage, detail: Option<&image::RgbImage>) -> Result<OcrPage, OcrError> {
        self.recognize_traced(img, detail).map(|t| t.0)
    }
}

impl StockmarkOcr {
    /// [`OcrEngine::recognize_detailed`], also returning NDLOCR's reading and the model's
    /// (to put them together again with [`super::read_page`] without the model).
    pub fn recognize_traced(&self, img: &image::RgbImage, detail: Option<&image::RgbImage>) -> Result<(OcrPage, OcrPage, Vec<Reading>), OcrError> {
        let ndl = self.ndl.recognize_detailed(img, detail)?;
        // A page NDLOCR read turned (a table printed sideways): its reading as it is.
        if ndl.turn != 0 {
            return Ok((ndl.clone(), ndl, Vec::new()));
        }
        // The model reads the sharper image; its boxes come out in the pixels of `img`.
        let src = detail.unwrap_or(img);
        let (w, h) = (img.width() as f32, img.height() as f32);
        let (page, readings) = read_page(&ndl, &mut |px| self.read(src, px, w, h))?;
        Ok((page, ndl, readings))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stockmark::{MAX_PIXELS, RETRY_PIXELS};

    #[test]
    fn pages_are_resized_like_the_training_images() {
        // A4 at 300 dpi, and at 150 dpi (enlarged to the band).
        let (w, h) = smart_resize(2480, 3508, MAX_PIXELS);
        assert!(w % 32 == 0 && h % 32 == 0 && (w * h) as f64 <= MAX_PIXELS && (w * h) as f64 >= MIN_PIXELS * 0.9, "{w}x{h}");
        let (w, h) = smart_resize(1240, 1754, MAX_PIXELS);
        assert!(w % 32 == 0 && h % 32 == 0 && (w * h) as f64 >= MIN_PIXELS, "{w}x{h}");
        let (w, h) = smart_resize(2480, 3508, RETRY_PIXELS);
        assert!((w * h) as f64 <= RETRY_PIXELS);
    }

    #[test]
    fn a_repeating_tail_is_a_loop() {
        let t: Vec<LlamaToken> = (0..200).map(|i| LlamaToken(if i < 50 { i } else { 7 + i % 3 })).collect();
        assert!(looping(&t));
        let t: Vec<LlamaToken> = (0..200).map(LlamaToken).collect();
        assert!(!looping(&t));
    }
}
