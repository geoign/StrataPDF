//! Model files: a manifest of downloadable sets, first-use download with
//! SHA-256 verification, and the local model directory.
//!
//! The built-in manifest can be overridden by `models.json` in the model
//! directory, so newer models can be added without changing code.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::OcrError;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ModelFile {
    pub name: String,
    pub url: String,
    pub sha256: String,
    pub size: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ModelSet {
    pub id: String,
    pub title: String,
    pub license: String,
    pub source: String,
    pub files: Vec<ModelFile>,
}

impl ModelSet {
    pub fn total_size(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }
    pub fn dir(&self) -> PathBuf {
        model_root().join(&self.id)
    }
    pub fn path(&self, name: &str) -> PathBuf {
        self.dir().join(name)
    }
    pub fn is_installed(&self) -> bool {
        self.files.iter().all(|f| std::fs::metadata(self.path(&f.name)).map(|m| m.len() == f.size).unwrap_or(false))
    }
}

/// NDLOCR-Lite 2.0.0.
const NDL_COMMIT: &str = "1f3adc7af311af1ce4cbbd4d9089f30781d01313";

fn ndl_file(path: &str, name: &str, sha256: &str, size: u64) -> ModelFile {
    ModelFile {
        name: name.into(),
        url: format!("https://raw.githubusercontent.com/ndl-lab/ndlocr-lite/{NDL_COMMIT}/src/{path}"),
        sha256: sha256.into(),
        size,
    }
}

const MFR_REV: &str = "1cef9f0bdcd6a4c63df7de1311fb0894593340cc";

fn mfr_file(name: &str, sha256: &str, size: u64) -> ModelFile {
    ModelFile { name: name.into(), url: format!("https://huggingface.co/breezedeus/pix2text-mfr-1.5/resolve/{MFR_REV}/{name}"), sha256: sha256.into(), size }
}

/// Stockmark-OCR in GGUF, converted for StrataPDF (geoign/Stockmark-OCR-GGUF on Hugging
/// Face): the language model in Q8_0 and the vision encoder in F16.
const STOCKMARK_REV: &str = "56238aab1df1ce0ba37dc47a2005a4825dc61b06";

fn stockmark_file(name: &str, sha256: &str, size: u64) -> ModelFile {
    ModelFile { name: name.into(), url: format!("https://huggingface.co/geoign/Stockmark-OCR-GGUF/resolve/{STOCKMARK_REV}/{name}"), sha256: sha256.into(), size }
}

pub fn builtin_sets() -> Vec<ModelSet> {
    vec![ModelSet {
        id: crate::stockmark::SET_ID.into(),
        title: "Stockmark-OCR（ストックマーク）高精度 OCR".into(),
        license: "Apache-2.0".into(),
        source: "https://huggingface.co/stockmark/Stockmark-OCR".into(),
        files: vec![
            stockmark_file(crate::stockmark::MODEL_FILE, "9201334169439b22e76b368e14abd694731d7cd6806e7ab16f601d7cfbc47976", 833592224),
            stockmark_file(crate::stockmark::MMPROJ_FILE, "5b6fa19fa6900f72824dcff47616d507929abe7c7804af24c42545aa2824b173", 204987040),
        ],
    }, ModelSet {
        id: "pix2text-mfr-1.5".into(),
        title: "Pix2Text MFR 1.5（数式を LaTeX に変換）".into(),
        license: "MIT".into(),
        source: "https://huggingface.co/breezedeus/pix2text-mfr-1.5".into(),
        files: vec![
            mfr_file("encoder_model.onnx", "080a3f660f08bc9ebcacdd96e34be6b6400f8c7e62d7cd0dd8251badc37f610b", 87510770),
            mfr_file("decoder_model.onnx", "917deb98e91a0453c5f234f58a0f32f9fb037de8527c7eb4ed394daf9e692f2a", 32026253),
            mfr_file("tokenizer.json", "4ffbeb2143e6a38324bb6111b7a8109530d38a076a8439aa5777535f0a32758a", 113168),
        ],
    }, ModelSet {
        // (Another version needs another id: installed files are told by their sizes,
        // and the 50-character model of 2.0.0 is as large as the one before it.)
        id: "ndlocr-lite-2.0.0".into(),
        title: "NDLOCR-Lite ver.2（国立国会図書館）日本語・縦書き対応".into(),
        license: "CC BY 4.0（レイアウトモデルは DINOv3 License も遵守）".into(),
        source: "https://github.com/ndl-lab/ndlocr-lite".into(),
        files: vec![
            ndl_file("model/deim-s-1024x1024-261124.onnx", "deim.onnx", "f9a41c8453dd687f370bee199fd6d47ecf583cc14f1d839a0b416db39b356e8c", 40280965),
            ndl_file(
                "model/parseq-ndl-24x256-30-tiny-499epoch-261124.onnx",
                "parseq30.onnx",
                "063ec5b3201bce79d56c3ad73b5726cf76ec6a82f42e11a89466ae683755296c",
                36738502,
            ),
            ndl_file(
                "model/parseq-ndl-24x384-50-tiny-278epoch-261124.onnx",
                "parseq50.onnx",
                "d3dd9e7733aeff5c9f50687c7da6e8d01915a0bf07cfbefe1d9ac58241c61471",
                37808553,
            ),
            ndl_file(
                "model/parseq-ndl-24x768-100-tiny-153epoch-261124.onnx",
                "parseq100.onnx",
                "06462b0dbd5b0b8508545c8c3d485cf20dbf4ffa652fe145e69c9e7457080602",
                42588187,
            ),
            ndl_file("config/NDLmoji.yaml", "NDLmoji.yaml", "f6ad5a2de444b495155866af811cf1a98309dcae3225db802767ea531a2dc529", 42434),
        ],
    }]
}

pub fn model_root() -> PathBuf {
    directories::ProjectDirs::from("", "", "StrataPDF").map(|d| d.data_local_dir().join("models")).unwrap_or_else(|| PathBuf::from("models"))
}

/// Built-in sets, replaced by entries with the same id from `models.json`.
pub fn sets() -> Vec<ModelSet> {
    let mut sets = builtin_sets();
    if let Ok(s) = std::fs::read_to_string(model_root().join("models.json"))
        && let Ok(extra) = serde_json::from_str::<Vec<ModelSet>>(&s)
    {
        for e in extra {
            match sets.iter_mut().find(|m| m.id == e.id) {
                Some(m) => *m = e,
                None => sets.push(e),
            }
        }
    }
    sets
}

pub fn set(id_prefix: &str) -> Option<ModelSet> {
    sets().into_iter().find(|s| s.id.starts_with(id_prefix))
}

/// Download missing files of a set. `progress(done_bytes, total_bytes)`.
pub fn install(set: &ModelSet, progress: &dyn Fn(u64, u64), cancel: &AtomicBool) -> Result<(), OcrError> {
    let dir = set.dir();
    std::fs::create_dir_all(&dir)?;
    let total = set.total_size();
    let mut done = 0u64;
    for f in &set.files {
        let dest = dir.join(&f.name);
        if std::fs::metadata(&dest).map(|m| m.len() == f.size).unwrap_or(false) {
            done += f.size;
            progress(done, total);
            continue;
        }
        download(&f.url, &dest, &f.sha256, &mut |n| {
            done += n;
            progress(done, total);
        }, cancel)?;
    }
    Ok(())
}

fn download(url: &str, dest: &Path, sha256: &str, on_bytes: &mut dyn FnMut(u64), cancel: &AtomicBool) -> Result<(), OcrError> {
    let part = dest.with_extension("part");
    let resp = ureq::get(url).call().map_err(|e| OcrError::Download(format!("{url}: {e}")))?;
    let mut reader = resp.into_body().into_reader();
    let mut out = std::fs::File::create(&part)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        if cancel.load(Ordering::Relaxed) {
            drop(out);
            let _ = std::fs::remove_file(&part);
            return Err(OcrError::Cancelled);
        }
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        out.write_all(&buf[..n])?;
        on_bytes(n as u64);
    }
    out.flush()?;
    drop(out);
    let got = hex::encode(hasher.finalize());
    if !got.eq_ignore_ascii_case(sha256) {
        let _ = std::fs::remove_file(&part);
        return Err(OcrError::Download(format!("checksum mismatch for {url}")));
    }
    std::fs::rename(&part, dest)?;
    Ok(())
}
