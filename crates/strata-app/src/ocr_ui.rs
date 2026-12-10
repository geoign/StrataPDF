//! Downloadable models (OCR, formula recognition): first-use download with a
//! confirmation dialog and progress, then background loading.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crossbeam_channel::{Receiver, unbounded};
use egui::{Id, Ui};
use serde::{Deserialize, Serialize};
use strata_core::ocr::{Device, OcrEngine, models};
use strata_ocr::formula::FormulaEngine;

/// The OCR the user chose.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum OcrChoice {
    /// NDLOCR-Lite.
    #[default]
    Standard,
    /// Stockmark-OCR on NDLOCR-Lite's lines: more accurate, several times slower.
    Accurate,
}

enum State<T: ?Sized> {
    Idle,
    Confirm,
    Downloading { done: Arc<AtomicU64>, total: u64, cancel: Arc<AtomicBool>, rx: Receiver<Result<(), String>> },
    Loading(Receiver<Result<Arc<T>, String>>),
    Ready(Arc<T>),
}

type Loader<T> = Arc<dyn Fn(&[models::ModelSet], Device) -> Result<Arc<T>, String> + Send + Sync>;

/// The downloadable model sets an engine needs and the engine built from them.
pub struct ModelSlot<T: ?Sized + Send + Sync + 'static> {
    set_ids: &'static [&'static str],
    state: State<T>,
    loader: Loader<T>,
    pub device: Device,
    pub waiting: bool,
    /// The user declined the download; do not ask again until re-enabled.
    pub declined: bool,
}

impl<T: ?Sized + Send + Sync + 'static> ModelSlot<T> {
    fn new(set_ids: &'static [&'static str], device: Device, loader: Loader<T>) -> Self {
        ModelSlot { set_ids, state: State::Idle, loader, device, waiting: false, declined: false }
    }

    fn sets(&self) -> Vec<models::ModelSet> {
        self.set_ids.iter().map(|id| models::set(id).expect("built-in model set")).collect()
    }

    pub fn is_installed(&self) -> bool {
        self.sets().iter().all(|s| s.is_installed())
    }

    /// The engine if ready; otherwise starts download (after confirmation) or loading.
    pub fn engine(&mut self, ctx: &egui::Context) -> Option<Arc<T>> {
        self.poll(ctx);
        match &self.state {
            State::Ready(e) => Some(e.clone()),
            State::Idle if self.declined => None,
            State::Idle => {
                if self.is_installed() {
                    self.start_loading(ctx);
                } else {
                    self.state = State::Confirm;
                }
                self.waiting = true;
                None
            }
            _ => {
                self.waiting = true;
                None
            }
        }
    }

    pub fn ready(&self) -> Option<Arc<T>> {
        match &self.state {
            State::Ready(e) => Some(e.clone()),
            _ => None,
        }
    }

    pub fn reset(&mut self) {
        if matches!(self.state, State::Ready(_)) {
            self.state = State::Idle;
        }
    }

    fn start_loading(&mut self, ctx: &egui::Context) {
        let (tx, rx) = unbounded();
        let (sets, device, loader, c) = (self.sets(), self.device, self.loader.clone(), ctx.clone());
        std::thread::Builder::new()
            .name("strata-model-load".into())
            .spawn(move || {
                let _ = tx.send(loader(&sets, device));
                c.request_repaint();
            })
            .ok();
        self.state = State::Loading(rx);
    }

    fn start_download(&mut self, ctx: &egui::Context) {
        let sets = self.sets();
        let total = sets.iter().map(|s| s.total_size()).sum();
        let done = Arc::new(AtomicU64::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = unbounded();
        let (d, c, cx) = (done.clone(), cancel.clone(), ctx.clone());
        std::thread::Builder::new()
            .name("strata-model-download".into())
            .spawn(move || {
                // (Progress over all the sets: files already there count as done.)
                let mut base = 0;
                let mut r = Ok(());
                for set in &sets {
                    r = models::install(set, &|n, _| {
                        d.store(base + n, Ordering::Relaxed);
                        cx.request_repaint();
                    }, &c)
                    .map_err(|e| e.to_string());
                    if r.is_err() {
                        break;
                    }
                    base += set.total_size();
                }
                let _ = tx.send(r);
                cx.request_repaint();
            })
            .ok();
        self.state = State::Downloading { done, total, cancel, rx };
    }

    fn poll(&mut self, ctx: &egui::Context) -> Option<String> {
        let mut err = None;
        let next = match &self.state {
            State::Downloading { rx, .. } => match rx.try_recv() {
                Ok(Ok(())) => Some(None),
                Ok(Err(e)) => {
                    err = Some(format!("モデルのダウンロードに失敗しました: {e}"));
                    Some(Some(State::Idle))
                }
                Err(_) => None,
            },
            State::Loading(rx) => match rx.try_recv() {
                Ok(Ok(e)) => Some(Some(State::Ready(e))),
                Ok(Err(e)) => {
                    err = Some(format!("モデルを読み込めません: {e}"));
                    Some(Some(State::Idle))
                }
                Err(_) => None,
            },
            _ => None,
        };
        match next {
            Some(Some(s)) => {
                if matches!(s, State::Idle) {
                    self.waiting = false;
                }
                self.state = s;
            }
            Some(None) => self.start_loading(ctx),
            None => {}
        }
        err
    }

    /// Dialogs and progress; returns an error message to surface, if any.
    pub fn ui(&mut self, ctx: &egui::Context) -> Option<String> {
        let err = self.poll(ctx);
        match &self.state {
            State::Confirm => {
                let sets: Vec<models::ModelSet> = self.sets().into_iter().filter(|s| !s.is_installed()).collect();
                let mut decision = None;
                egui::Modal::new(Id::new(("model-download", self.set_ids[0]))).show(ctx, |ui: &mut Ui| {
                    ui.set_width(460.0);
                    ui.heading("モデルのダウンロード");
                    for set in &sets {
                        ui.label(format!("{}\n容量 {:.0} MB・ライセンス {}", set.title, set.total_size() as f64 / 1e6, set.license));
                        ui.hyperlink(&set.source);
                    }
                    if sets.len() > 1 {
                        ui.label(format!("合計 {:.0} MB", sets.iter().map(|s| s.total_size()).sum::<u64>() as f64 / 1e6));
                    }
                    ui.label(format!("保存先: {}", models::model_root().display()));
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.button("ダウンロードする").clicked() {
                            decision = Some(true);
                        }
                        if ui.button("やめる").clicked() {
                            decision = Some(false);
                        }
                    });
                });
                match decision {
                    Some(true) => self.start_download(ctx),
                    Some(false) => {
                        self.state = State::Idle;
                        self.waiting = false;
                        self.declined = true;
                    }
                    None => {}
                }
            }
            State::Downloading { done, total, cancel, .. } => {
                let frac = done.load(Ordering::Relaxed) as f32 / (*total).max(1) as f32;
                let cancel = cancel.clone();
                let title = self.sets().into_iter().map(|s| s.title).collect::<Vec<_>>().join("\n");
                egui::Window::new("モデルをダウンロード中")
                    .id(Id::new(("model-dl", self.set_ids[0])))
                    .collapsible(false)
                    .resizable(false)
                    .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                    .show(ctx, |ui| {
                        ui.label(title);
                        ui.add(egui::ProgressBar::new(frac).show_percentage().desired_width(320.0));
                        if ui.button("中止").clicked() {
                            cancel.store(true, Ordering::Relaxed);
                        }
                    });
            }
            _ => {}
        }
        err
    }

    pub fn busy(&self) -> bool {
        matches!(self.state, State::Confirm | State::Downloading { .. })
    }

    pub fn status(&self) -> Option<&'static str> {
        match self.state {
            State::Downloading { .. } => Some("モデルをダウンロード中"),
            State::Loading(_) => Some("モデルを読み込み中"),
            _ => None,
        }
    }
}

/// The model sets of the accurate OCR: Stockmark-OCR, and NDLOCR-Lite for the lines.
const ACCURATE_SETS: &[&str] = &[strata_ocr::stockmark::SET_ID, "ndlocr-lite"];

/// OCR and formula engines shared by all tabs.
pub struct OcrManager {
    /// The standard OCR (NDLOCR-Lite); also reads the cells of tables.
    pub ocr: ModelSlot<dyn OcrEngine>,
    /// The accurate OCR (Stockmark-OCR on NDLOCR-Lite's lines).
    pub accurate: ModelSlot<dyn OcrEngine>,
    pub formula: ModelSlot<dyn FormulaEngine>,
    choice: OcrChoice,
}

impl OcrManager {
    pub fn new(device: Device, choice: OcrChoice) -> OcrManager {
        let ocr_loader: Loader<dyn OcrEngine> =
            Arc::new(|sets, dev| strata_ocr::ndl::NdlOcr::load(&sets[0], dev).map(|e| Arc::new(e) as Arc<dyn OcrEngine>).map_err(|e| e.to_string()));
        #[cfg(feature = "stockmark")]
        let accurate_loader: Loader<dyn OcrEngine> = Arc::new(|sets, dev| {
            strata_ocr::stockmark::StockmarkOcr::load(&sets[0], &sets[1], dev).map(|e| Arc::new(e) as Arc<dyn OcrEngine>).map_err(|e| e.to_string())
        });
        #[cfg(not(feature = "stockmark"))]
        let accurate_loader: Loader<dyn OcrEngine> = Arc::new(|_, _| Err("この版には高精度 OCR が入っていません".into()));
        let formula_loader: Loader<dyn FormulaEngine> =
            Arc::new(|sets, _| strata_ocr::formula::Pix2TextMfr::load(&sets[0]).map(|e| Arc::new(e) as Arc<dyn FormulaEngine>).map_err(|e| e.to_string()));
        OcrManager {
            ocr: ModelSlot::new(&["ndlocr-lite"], device, ocr_loader),
            accurate: ModelSlot::new(ACCURATE_SETS, device, accurate_loader),
            formula: ModelSlot::new(&["pix2text-mfr"], Device::Cpu, formula_loader),
            choice: if strata_ocr::stockmark::AVAILABLE { choice } else { OcrChoice::Standard },
        }
    }

    /// The engine of the chosen OCR, if ready; otherwise starts its download (after
    /// confirmation) or loading.
    pub fn engine(&mut self, ctx: &egui::Context) -> Option<Arc<dyn OcrEngine>> {
        match self.choice {
            OcrChoice::Standard => self.ocr.engine(ctx),
            OcrChoice::Accurate => self.accurate.engine(ctx),
        }
    }

    /// Name of the chosen engine in OCR records.
    pub fn engine_name(&self) -> &'static str {
        match self.choice {
            OcrChoice::Standard => strata_ocr::ndl::ENGINE,
            OcrChoice::Accurate => strata_ocr::stockmark::ENGINE,
        }
    }

    pub fn set_choice(&mut self, c: OcrChoice) {
        self.choice = c;
        if c == OcrChoice::Accurate {
            self.accurate.declined = false;
        }
    }

    pub fn set_device(&mut self, d: Device) {
        self.ocr.device = d;
        self.ocr.reset();
        self.accurate.device = d;
        self.accurate.reset();
    }

    pub fn ui(&mut self, ctx: &egui::Context) -> Option<String> {
        let a = self.ocr.ui(ctx);
        let b = self.accurate.ui(ctx);
        let c = self.formula.ui(ctx);
        a.or(b).or(c)
    }

    pub fn status(&self) -> Option<&'static str> {
        self.ocr.status().or(self.accurate.status()).or(self.formula.status())
    }

    /// A dialog of any slot is showing (native child windows must hide).
    pub fn dialog_open(&self) -> bool {
        self.ocr.busy() || self.accurate.busy() || self.formula.busy()
    }
}
