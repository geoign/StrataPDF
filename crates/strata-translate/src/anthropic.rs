//! Anthropic Messages API with a JSON-schema answer (`output_config.format`).
//! Its OpenAI-compatible endpoint ignores `response_format`, so it is not used.

use std::sync::atomic::AtomicBool;
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::{Batch, Error, PROMPT_VERSION, SYSTEM_PROMPT, Translator};

pub struct Anthropic {
    key: String,
    model: String,
    agent: ureq::Agent,
}

impl Anthropic {
    pub fn new(key: String, model: &str) -> Anthropic {
        let config = ureq::Agent::config_builder().http_status_as_error(false).timeout_global(Some(Duration::from_secs(600))).build();
        Anthropic { key, model: model.to_string(), agent: config.into() }
    }

    fn body(&self, batch: &Batch) -> Map<String, Value> {
        let mut body = Map::new();
        body.insert("model".into(), json!(self.model));
        body.insert("max_tokens".into(), json!(16000));
        body.insert("system".into(), json!(SYSTEM_PROMPT));
        body.insert("messages".into(), json!([{"role": "user", "content": crate::user_prompt(batch)}]));
        let mut output = Map::new();
        output.insert("format".into(), json!({"type": "json_schema", "schema": crate::answer_schema()}));
        match thinking(&self.model) {
            Thinking::OffByDefault => {}
            Thinking::Disable => {
                body.insert("thinking".into(), json!({"type": "disabled"}));
            }
            Thinking::LowEffort => {
                output.insert("effort".into(), json!("low"));
            }
        }
        body.insert("output_config".into(), Value::Object(output));
        if has_fallback(&self.model) {
            body.insert("fallbacks".into(), json!("default"));
        }
        body
    }
}

/// How to keep thinking short: it is billed as output and translation needs
/// little of it.
#[derive(Debug, PartialEq, Eq)]
enum Thinking {
    /// Does not think unless asked, and rejects `effort`.
    OffByDefault,
    /// Accepts `thinking: disabled`.
    Disable,
    /// Thinks by default; the newer models cannot turn it off.
    LowEffort,
}

/// Only older models are listed, so that a newer one typed in by its ID gets the
/// settings that current models accept.
fn thinking(model: &str) -> Thinking {
    if model.starts_with("claude-haiku-4") || model.starts_with("claude-3") {
        Thinking::OffByDefault
    } else if matches!(model, "claude-sonnet-5" | "claude-opus-5") || model.starts_with("claude-sonnet-4") || model.starts_with("claude-opus-4") {
        Thinking::Disable
    } else {
        Thinking::LowEffort
    }
}

/// Models whose safety classifiers may decline a harmless paper (virology, for
/// example) and for which the API can retry on the model it recommends. Haiku
/// has no such fallback.
fn has_fallback(model: &str) -> bool {
    matches!(model, "claude-opus-5-6" | "claude-opus-5-5" | "claude-sonnet-5-6" | "claude-sonnet-5-5" | "claude-fable-5-2" | "claude-fable-5-1")
}

/// Why an answer that came back with HTTP 200 must not be used.
fn check_stop(stop_reason: Option<&str>) -> Result<(), Error> {
    match stop_reason {
        Some("max_tokens") => Err(Error::TooLong),
        Some("refusal") => Err(Error::Other("安全上の理由で応答が拒否されました".into())),
        // The JSON may be cut short; sending the request again can succeed.
        Some("schema_enforcement_failed") => Err(Error::Other("応答が決められた形式になりませんでした".into())),
        _ => Ok(()),
    }
}

fn api_error(status: u16, body: &str, retry: Option<Duration>) -> Error {
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let msg: String = v["error"]["message"].as_str().unwrap_or(body).chars().take(300).collect();
    match status {
        401 | 403 => Error::Auth(msg),
        400 if msg.contains("credit balance") => Error::Billing(msg),
        429 => Error::RateLimited { retry_after: retry, daily: false, message: msg },
        // Overloaded: retried by the job like other transient errors.
        _ => Error::Other(format!("HTTP {status}: {msg}")),
    }
}

impl Translator for Anthropic {
    fn id(&self) -> String {
        format!("anthropic-{}-v{PROMPT_VERSION}", self.model)
    }

    fn label(&self) -> String {
        format!("Anthropic API（{}）", self.model)
    }

    fn chunk_chars(&self) -> (usize, usize) {
        (2500, 10000)
    }

    fn translate(&self, batch: &Batch, _cancel: &AtomicBool) -> Result<Vec<(usize, String)>, Error> {
        let mut req = self
            .agent
            .post("https://api.anthropic.com/v1/messages")
            .header("x-api-key", &self.key)
            .header("anthropic-version", "2023-06-01")
            .header("Content-Type", "application/json");
        if has_fallback(&self.model) {
            req = req.header("anthropic-beta", "server-side-fallback-2026-07-01");
        }
        let mut resp = req.send(Value::Object(self.body(batch)).to_string()).map_err(|e| Error::Other(e.to_string()))?;
        let status = resp.status().as_u16();
        let retry = crate::retry_after(&resp);
        let text = resp.body_mut().with_config().limit(64 << 20).read_to_string().map_err(|e| Error::Other(e.to_string()))?;
        if status != 200 {
            return Err(api_error(status, &text, retry));
        }
        let v: Value = serde_json::from_str(&text).map_err(|e| Error::Other(format!("応答を解釈できません: {e}")))?;
        check_stop(v["stop_reason"].as_str())?;
        let out: String = v["content"]
            .as_array()
            .map(|a| a.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect())
            .unwrap_or_default();
        if out.is_empty() {
            return Err(Error::Other("訳文が返りませんでした".into()));
        }
        crate::parse_answer(&out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(model: &str) -> Value {
        let batch = Batch { title: "T", context: "C", items: vec![(1, "Some text.")], glossary: Vec::new() };
        Value::Object(Anthropic::new(String::new(), model).body(&batch))
    }

    #[test]
    fn thinking_settings_per_model() {
        // Current models reject `disabled`, and older ones reject `effort`.
        for m in ["claude-opus-5-6", "claude-sonnet-5-6", "claude-haiku-5-5", "claude-opus-5-5", "claude-sonnet-5-5", "claude-fable-5-2"] {
            let b = body(m);
            assert_eq!(b["output_config"]["effort"], "low", "{m}");
            assert!(b.get("thinking").is_none(), "{m}");
        }
        for m in ["claude-sonnet-5", "claude-opus-5", "claude-opus-4-8", "claude-sonnet-4-6"] {
            let b = body(m);
            assert_eq!(b["thinking"]["type"], "disabled", "{m}");
            assert!(b["output_config"].get("effort").is_none(), "{m}");
        }
        let b = body("claude-haiku-4-5");
        assert!(b.get("thinking").is_none() && b["output_config"].get("effort").is_none());
        assert_eq!(b["output_config"]["format"]["type"], "json_schema");
    }

    #[test]
    fn fallback_only_where_offered() {
        assert_eq!(body("claude-opus-5-6")["fallbacks"], "default");
        assert_eq!(body("claude-sonnet-5-6")["fallbacks"], "default");
        assert!(body("claude-haiku-5-5").get("fallbacks").is_none());
        assert!(body("claude-sonnet-5").get("fallbacks").is_none());
    }

    #[test]
    fn unusable_answers() {
        assert!(check_stop(Some("end_turn")).is_ok());
        assert!(matches!(check_stop(Some("max_tokens")), Err(Error::TooLong)));
        assert!(matches!(check_stop(Some("refusal")), Err(Error::Other(_))));
        assert!(matches!(check_stop(Some("schema_enforcement_failed")), Err(Error::Other(_))));
    }
}
