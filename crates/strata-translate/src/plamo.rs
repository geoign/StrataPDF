//! PLaMo API (Preferred Networks), an OpenAI-compatible service.
//!
//! The translation models (`plamo-3.0-translate` and its free trial) take one
//! text per request: no system prompt, the text as the only user message, and
//! the target language, register and document context as template arguments.
//! The items of a batch are therefore sent one by one, a few at a time. The
//! general models (PLaMo Prime) answer the shared JSON prompt like any other
//! chat model and go through [`OpenAiCompat`].

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::{Value, json};

use crate::openai::{Flavor, OpenAiCompat};
use crate::{Batch, Error, Translator};

pub const BASE: &str = "https://api.platform.preferredai.jp/v1";
/// Requests in flight at once.
const WORKERS: usize = 4;
/// Bumped when the request changes, so that cached translations are redone.
const VERSION: u32 = 1;

/// The model is one of the translation models (rather than a chat model).
pub fn is_translate_model(model: &str) -> bool {
    model.contains("translate")
}

pub fn build(key: Option<String>, model: &str) -> Arc<dyn Translator> {
    if is_translate_model(model) {
        Arc::new(PlamoTranslate::new(BASE, key.unwrap_or_default(), model))
    } else {
        Arc::new(OpenAiCompat::new(Flavor::Plamo, BASE, key, model))
    }
}

pub struct PlamoTranslate {
    base: String,
    key: String,
    model: String,
    agent: ureq::Agent,
    /// Translations that arrived in a request round that then hit the rate limit,
    /// by source hash; handed out when the same items are asked for again.
    held: Mutex<HashMap<u64, String>>,
}

/// What became of one item.
enum Outcome {
    Done(String),
    /// This item failed; the others may still succeed.
    Failed { message: String, too_long: bool },
    /// Every further request would fail the same way (key, credit, rate limit).
    Stop(Error),
}

/// Text as the model reads it best: full-width Latin letters and digits made
/// half-width (the model otherwise writes unrelated text), and the reserved
/// `<|plamo:` marker broken up (the API refuses requests that contain it).
fn prepare(s: &str) -> String {
    let s: String = s
        .chars()
        .map(|c| match c {
            '\u{FF10}'..='\u{FF19}' | '\u{FF21}'..='\u{FF3A}' | '\u{FF41}'..='\u{FF5A}' => char::from_u32(c as u32 - 0xFEE0).unwrap_or(c),
            _ => c,
        })
        .collect();
    s.replace("<|plamo:", "< |plamo:")
}

impl PlamoTranslate {
    pub fn new(base: &str, key: String, model: &str) -> PlamoTranslate {
        let config = ureq::Agent::config_builder().http_status_as_error(false).timeout_global(Some(Duration::from_secs(300))).build();
        PlamoTranslate {
            base: base.trim_end_matches('/').to_string(),
            key: key.trim().to_string(),
            model: model.to_string(),
            agent: config.into(),
            held: Mutex::new(HashMap::new()),
        }
    }

    /// The request for one text; `glossary` holds the batch's entries, of which
    /// those that occur in `text` are sent.
    fn body(&self, text: &str, title: &str, context: &str, glossary: &[(&str, &str)]) -> Value {
        let mut kwargs = json!({"target_lang": "ja", "form": "plain"});
        let terms: Vec<Value> = glossary
            .iter()
            .filter(|(s, _)| crate::glossary::occurs(text, s))
            .map(|(s, t)| json!({"source": prepare(s), "target": prepare(t)}))
            .collect();
        if !terms.is_empty() {
            kwargs["glossary"] = Value::Array(terms);
        }
        // The beginning of the document, for terminology (the API's `context`).
        if !context.trim().is_empty() {
            let c = if title.trim().is_empty() { context.trim().to_string() } else { format!("{}\n\n{}", title.trim(), context.trim()) };
            kwargs["context"] = json!(prepare(&c));
        }
        json!({
            "model": self.model,
            "messages": [{"role": "user", "content": prepare(text)}],
            "chat_template_kwargs": kwargs,
            "temperature": 0,
        })
    }

    fn one(&self, text: &str, batch: &Batch) -> Outcome {
        let failed = |message: String| Outcome::Failed { message, too_long: false };
        let body = self.body(text, batch.title, batch.context, &batch.glossary);
        let resp = self
            .agent
            .post(format!("{}/chat/completions", self.base))
            .header("Content-Type", "application/json")
            .header("Authorization", format!("Bearer {}", self.key))
            .send(body.to_string());
        let mut resp = match resp {
            Ok(r) => r,
            Err(e) => return failed(format!("PLaMo API: {e}")),
        };
        let status = resp.status().as_u16();
        let retry = crate::retry_after(&resp);
        let text = match resp.body_mut().with_config().limit(16 << 20).read_to_string() {
            Ok(t) => t,
            Err(e) => return failed(e.to_string()),
        };
        if status == 200 {
            let v: Value = match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(e) => return failed(format!("応答を解釈できません: {e}")),
            };
            let choice = &v["choices"][0];
            if choice["finish_reason"].as_str() == Some("length") {
                return Outcome::Failed { message: "出力が長すぎて途中で切れました".into(), too_long: true };
            }
            let content = choice["message"]["content"].as_str().unwrap_or_default().trim();
            if content.is_empty() {
                return failed("訳文が返りませんでした（空の応答）".into());
            }
            return Outcome::Done(content.to_string());
        }
        let (msg, code) = crate::openai::error_message(&text);
        match status {
            401 | 403 => Outcome::Stop(Error::Auth(msg)),
            402 => Outcome::Stop(Error::Billing(msg)),
            429 if code == "insufficient_quota" => Outcome::Stop(Error::Billing(msg)),
            429 => Outcome::Stop(Error::RateLimited { retry_after: retry, daily: false, message: msg }),
            _ => failed(format!("HTTP {status}: {msg}")),
        }
    }
}

impl Translator for PlamoTranslate {
    fn id(&self) -> String {
        format!("plamo-{}-t{VERSION}", self.model)
    }

    fn label(&self) -> String {
        format!("PLaMo API（{}）", self.model)
    }

    fn chunk_chars(&self) -> (usize, usize) {
        // One request per item, so the size only sets how often progress is reported.
        (1500, 6000)
    }

    fn translate(&self, batch: &Batch, cancel: &AtomicBool) -> Result<Vec<(usize, String)>, Error> {
        let mut out = Vec::new();
        let mut todo = Vec::new();
        {
            let mut held = self.held.lock();
            for &(id, text) in &batch.items {
                match held.remove(&crate::text_hash(text)) {
                    Some(t) => out.push((id, t)),
                    None => todo.push((id, text)),
                }
            }
        }
        let next = AtomicUsize::new(0);
        let stop: Mutex<Option<Error>> = Mutex::new(None);
        let results: Mutex<Vec<(usize, Outcome)>> = Mutex::new(Vec::new());
        std::thread::scope(|s| {
            for _ in 0..WORKERS.min(todo.len()) {
                s.spawn(|| {
                    loop {
                        if cancel.load(Ordering::Relaxed) || stop.lock().is_some() {
                            return;
                        }
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(&(id, text)) = todo.get(i) else { return };
                        let r = self.one(text, batch);
                        if let Outcome::Stop(e) = &r {
                            stop.lock().get_or_insert_with(|| e.clone());
                        }
                        results.lock().push((id, r));
                    }
                });
            }
        });
        let results = results.into_inner();
        let mut failures = Vec::new();
        for (id, r) in results {
            match r {
                Outcome::Done(t) => out.push((id, t)),
                Outcome::Failed { message, too_long } => failures.push((message, too_long)),
                Outcome::Stop(_) => {}
            }
        }
        let stopped = if cancel.load(Ordering::Relaxed) { Some(Error::Cancelled) } else { stop.into_inner() };
        if let Some(e) = stopped {
            // Keep what did arrive for the retry of this batch.
            let mut held = self.held.lock();
            let by_id: HashMap<usize, &str> = batch.items.iter().copied().collect();
            for (id, t) in out {
                if let Some(text) = by_id.get(&id) {
                    held.insert(crate::text_hash(text), t);
                }
            }
            return Err(e);
        }
        if out.is_empty()
            && let Some((message, too_long)) = failures.into_iter().next()
        {
            return Err(if too_long && batch.items.len() == 1 { Error::TooLong } else { Error::Other(message) });
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    #[test]
    fn text_preparation() {
        assert_eq!(prepare("ＧＰＳ　ｄａｔａ（２０１９）"), "GPS　data（2019）");
        assert_eq!(prepare("a <|plamo:op|> b"), "a < |plamo:op|> b");
        assert!(is_translate_model("plamo-3.0-translate-trial"));
        assert!(!is_translate_model("plamo-3.1-prime"));
    }

    #[test]
    fn request_body() {
        let e = PlamoTranslate::new(BASE, "k".into(), "plamo-3.0-translate");
        let b = e.body("Ｔｅｘｔ at 900 m bsl", "A title", "Abstract.", &[("bsl", "海面下"), ("dyke", "岩脈")]);
        assert_eq!(b["messages"].as_array().unwrap().len(), 1);
        assert_eq!(b["messages"][0]["role"], "user");
        assert_eq!(b["messages"][0]["content"], "Text at 900 m bsl");
        assert_eq!(b["chat_template_kwargs"]["glossary"], json!([{"source": "bsl", "target": "海面下"}]));
        assert_eq!(b["chat_template_kwargs"]["target_lang"], "ja");
        assert_eq!(b["chat_template_kwargs"]["form"], "plain");
        assert_eq!(b["chat_template_kwargs"]["context"], "A title\n\nAbstract.");
        let plain = e.body("x", "A title", "", &[]);
        assert!(plain["chat_template_kwargs"].get("context").is_none());
        assert!(plain["chat_template_kwargs"].get("glossary").is_none());
    }

    /// A server answering `[ja] <content>`, or 429 for the first request whose
    /// content contains "busy".
    fn mock() -> String {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let busy_once = Arc::new(AtomicBool::new(true));
        std::thread::spawn(move || {
            for conn in l.incoming() {
                let Ok(mut conn) = conn else { continue };
                let busy_once = busy_once.clone();
                std::thread::spawn(move || {
                    let mut r = BufReader::new(conn.try_clone().unwrap());
                    let mut len = 0;
                    let mut auth = String::new();
                    loop {
                        let mut line = String::new();
                        if r.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                            break;
                        }
                        let lower = line.to_ascii_lowercase();
                        if let Some(v) = lower.strip_prefix("content-length:") {
                            len = v.trim().parse().unwrap();
                        }
                        if lower.starts_with("authorization:") {
                            auth = line["authorization:".len()..].trim().to_string();
                        }
                    }
                    let mut body = vec![0; len];
                    r.read_exact(&mut body).unwrap();
                    let v: Value = serde_json::from_slice(&body).unwrap();
                    let content = v["messages"][0]["content"].as_str().unwrap_or_default().to_string();
                    let (status, answer) = if auth != "Bearer good" {
                        (401, json!({"error": {"message": "invalid api key"}}))
                    } else if content.contains("busy") && busy_once.swap(false, Ordering::SeqCst) {
                        (429, json!({"error": {"message": "rate limited"}}))
                    } else {
                        (200, json!({"choices": [{"message": {"role": "assistant", "content": format!("[ja] {content}")}, "finish_reason": "stop"}]}))
                    };
                    let a = answer.to_string();
                    let extra = if status == 429 { "Retry-After: 1\r\n" } else { "" };
                    let _ = write!(conn, "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{a}", a.len());
                });
            }
        });
        format!("http://{addr}/v1")
    }

    #[test]
    fn batch_rate_limit_and_auth() {
        let base = mock();
        let e = PlamoTranslate::new(&base, "good".into(), "plamo-3.0-translate");
        let texts = ["one", "two", "busy three", "four", "five", "six"];
        let batch = Batch { title: "T", context: "C", items: texts.iter().enumerate().map(|(i, t)| (i * 10, *t)).collect(), glossary: vec![] };
        let cancel = AtomicBool::new(false);
        // The rate limit stops the round; what arrived is kept for the retry.
        match e.translate(&batch, &cancel) {
            Err(Error::RateLimited { retry_after, .. }) => assert_eq!(retry_after, Some(Duration::from_secs(1))),
            r => panic!("{r:?}"),
        }
        let mut got = e.translate(&batch, &cancel).unwrap();
        got.sort();
        let want: Vec<(usize, String)> = texts.iter().enumerate().map(|(i, t)| (i * 10, format!("[ja] {t}"))).collect();
        assert_eq!(got, want);
        assert!(e.held.lock().is_empty());

        let bad = PlamoTranslate::new(&base, "bad".into(), "plamo-3.0-translate");
        assert!(matches!(bad.translate(&batch, &cancel), Err(Error::Auth(_))));
    }
}
