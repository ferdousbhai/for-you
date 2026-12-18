//! Decision-model (`classifier`) request validation and response formatting:
//! typed `choice`, `bool`, and `score`
//! questions evaluated over one item or a batch without taking conversation
//! admission.
use crate::turn::Usage;
use serde_json::{Map, Value, json};

/// Bounded body size for `POST /api/decide` (bounds HTTP request allocation).
pub const MAX_DECIDE_BODY_BYTES: usize = 4 * 1_048_576;

/// What a decision request fails with when neither a local nor a cloud decision model is available.
pub const NO_DECISION_MODEL: &str = "No decision model is available on this machine: run `omarchy models use ghost-decision-0.8b` (`for-you setup --decision local`) for the local model, or use cloud `google/gemini-decision-2` (`for-you setup --decision google`, `for-you decide model list` shows available models).";

#[derive(Clone, Debug, PartialEq)]
pub struct DecisionItem {
    pub state: Value,
    pub images: Vec<Value>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DecisionRequest {
    pub items: Vec<DecisionItem>,
    pub questions: Map<String, Value>,
    pub batch: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DecisionResponse {
    pub model: String,
    pub cloud: bool,
    pub results: Vec<Value>,
    pub usage: Usage,
}

impl DecisionResponse {
    pub fn usage_json(&self) -> Value {
        json!({
            "input": self.usage.input,
            "cacheRead": self.usage.cache_read,
            "cacheWrite": self.usage.cache_write,
            "output": self.usage.output,
            "cost": self.usage.cost,
        })
    }

    /// Encode the HTTP response body for single-item or batch mode.
    /// In single-item mode, a provider failure on that item is returned as `Err` so the route answers 502.
    pub fn to_http_json(&self, batch: bool) -> Result<Value, String> {
        let place = if self.cloud { "cloud" } else { "local" };
        if !batch {
            let first = self.results.first().ok_or_else(|| "Decision model returned no result.".to_string())?;
            if first["ok"] != Value::Bool(true) {
                return Err(first["error"].as_str().unwrap_or("Decision failed.").to_string());
            }
            return Ok(json!({
                "model": self.model,
                "where": place,
                "answers": first["answers"],
                "usage": self.usage_json(),
            }));
        }
        let results: Vec<Value> = self
            .results
            .iter()
            .map(|entry| {
                if entry["ok"] == Value::Bool(true) {
                    json!({ "ok": true, "answers": entry["answers"] })
                } else {
                    json!({ "ok": false, "error": entry["error"].as_str().unwrap_or("Decision failed.") })
                }
            })
            .collect();
        Ok(json!({
            "model": self.model,
            "where": place,
            "results": results,
            "usage": self.usage_json(),
        }))
    }
}

fn validate_images(raw: Option<&Value>, label: &str) -> Result<Vec<Value>, String> {
    let Some(raw) = raw else { return Ok(Vec::new()) };
    if raw.is_null() {
        return Ok(Vec::new());
    }
    let list = raw.as_array().ok_or_else(|| format!("{label} must be a list of image objects."))?;
    let mut out = Vec::with_capacity(list.len());
    for (index, item) in list.iter().enumerate() {
        let obj = item.as_object().ok_or_else(|| format!("{label}[{index}] must be an object."))?;
        let kind = obj.get("type").and_then(Value::as_str).unwrap_or("image");
        if kind != "image" {
            return Err(format!("{label}[{index}].type must be \"image\"."));
        }
        let data = obj
            .get("data")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_')))
            .ok_or_else(|| format!("{label}[{index}].data must be a non-empty base64 string."))?;
        let mime = obj
            .get("mimeType")
            .and_then(Value::as_str)
            .filter(|s| {
                s.len() <= 64
                    && s.strip_prefix("image/").is_some_and(|sub| {
                        !sub.is_empty() && sub.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'+' | b'-'))
                    })
            })
            .ok_or_else(|| format!("{label}[{index}].mimeType must be a valid image/* MIME type."))?;
        out.push(json!({ "type": "image", "data": data, "mimeType": mime }));
    }
    Ok(out)
}

fn validate_question(id: &str, raw: &Value) -> Result<Value, String> {
    if id.trim().is_empty() {
        return Err("Question IDs must be non-empty.".to_string());
    }
    let obj = raw.as_object().ok_or_else(|| format!("Question \"{id}\" must be a JSON object."))?;
    let kind = obj
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("Question \"{id}\" must have a \"type\" (\"choice\", \"bool\", or \"score\")."))?;
    let instructions = obj
        .get("instructions")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("Question \"{id}\" must have non-empty \"instructions\"."))?;
    match kind {
        "choice" => {
            let criteria = obj
                .get("criteria")
                .and_then(Value::as_object)
                .ok_or_else(|| format!("Choice question \"{id}\" must have a \"criteria\" object mapping options to descriptions."))?;
            if criteria.len() < 2 || criteria.len() > 255 {
                return Err(format!("Choice question \"{id}\" must have between 2 and 255 options."));
            }
            let mut normalized = Map::new();
            for (option, desc) in criteria {
                if option.trim().is_empty() {
                    return Err(format!("Choice question \"{id}\" has an empty option key."));
                }
                let text = desc.as_str().ok_or_else(|| format!("Choice question \"{id}\" option \"{option}\" must have a string description."))?;
                normalized.insert(option.clone(), Value::String(text.to_string()));
            }
            Ok(json!({ "type": "choice", "instructions": instructions, "criteria": normalized }))
        }
        "score" => {
            let criteria = obj
                .get("criteria")
                .and_then(Value::as_array)
                .ok_or_else(|| format!("Score question \"{id}\" must have a \"criteria\" list of level descriptions."))?;
            if criteria.len() < 2 || criteria.len() > 255 {
                return Err(format!("Score question \"{id}\" must have between 2 and 255 levels."));
            }
            let mut levels = Vec::with_capacity(criteria.len());
            for (index, level) in criteria.iter().enumerate() {
                let text = level
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| format!("Score question \"{id}\" level {index} must be a non-empty string."))?;
                levels.push(Value::String(text.to_string()));
            }
            Ok(json!({ "type": "score", "instructions": instructions, "criteria": levels }))
        }
        "bool" => {
            let (true_desc, false_desc) = match obj.get("criteria") {
                None | Some(Value::Null) => (String::new(), String::new()),
                Some(Value::Object(map)) => {
                    let t = match map.get("true") {
                        None | Some(Value::Null) => String::new(),
                        Some(Value::String(s)) => s.clone(),
                        _ => return Err(format!("Bool question \"{id}\" criteria.true must be a string.")),
                    };
                    let f = match map.get("false") {
                        None | Some(Value::Null) => String::new(),
                        Some(Value::String(s)) => s.clone(),
                        _ => return Err(format!("Bool question \"{id}\" criteria.false must be a string.")),
                    };
                    (t, f)
                }
                _ => return Err(format!("Bool question \"{id}\" \"criteria\" must be an object with optional \"true\" and \"false\" strings.")),
            };
            Ok(json!({
                "type": "bool",
                "instructions": instructions,
                "criteria": { "true": true_desc, "false": false_desc },
            }))
        }
        other => Err(format!("Question \"{id}\" has unsupported type \"{other}\"; use \"choice\", \"bool\", or \"score\".")),
    }
}

/// Validate and normalize one `POST /api/decide` request body.
pub fn parse_request(body: &Map<String, Value>) -> Result<DecisionRequest, String> {
    let has_state = body.contains_key("state");
    let has_items = body.contains_key("items");
    if has_state == has_items {
        return Err("Request must contain either \"state\" (single item) or \"items\" (batch), not both.".to_string());
    }

    let raw_questions = body
        .get("questions")
        .and_then(Value::as_object)
        .filter(|map| !map.is_empty())
        .ok_or_else(|| "\"questions\" must be a non-empty JSON object.".to_string())?;
    let mut questions = Map::new();
    for (id, question) in raw_questions {
        questions.insert(id.clone(), validate_question(id, question)?);
    }

    let (items, batch) = if has_state {
        if body.get("state").is_some_and(Value::is_null) {
            return Err("\"state\" must not be null.".to_string());
        }
        let images = validate_images(body.get("images"), "\"images\"")?;
        (vec![DecisionItem { state: body["state"].clone(), images }], false)
    } else {
        if body.contains_key("images") {
            return Err("Top-level \"images\" is only valid with \"state\"; attach images per item in \"items\".".to_string());
        }
        let list = body
            .get("items")
            .and_then(Value::as_array)
            .filter(|list| !list.is_empty())
            .ok_or_else(|| "\"items\" must be a non-empty list.".to_string())?;
        let mut parsed = Vec::with_capacity(list.len());
        for (index, item) in list.iter().enumerate() {
            if item.is_null() {
                return Err(format!("items[{index}] must not be null."));
            }
            // Only unwrap `{ state, images }` when the object has `images` and no other payload keys,
            // so domain objects that happen to carry a `"state": "open"` field stay intact.
            let is_envelope = item
                .as_object()
                .is_some_and(|obj| obj.contains_key("state") && obj.contains_key("images") && obj.keys().all(|k| k == "state" || k == "images"));
            if is_envelope {
                let obj = item.as_object().expect("checked");
                if obj["state"].is_null() {
                    return Err(format!("items[{index}].state must not be null."));
                }
                let images = validate_images(obj.get("images"), &format!("items[{index}].images"))?;
                parsed.push(DecisionItem { state: obj["state"].clone(), images });
            } else {
                parsed.push(DecisionItem { state: item.clone(), images: Vec::new() });
            }
        }
        (parsed, true)
    };

    Ok(DecisionRequest { items, questions, batch })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_questions() -> Value {
        json!({
            "action": {
                "type": "choice",
                "instructions": "How to handle this email?",
                "criteria": { "handle": "Reply", "archive": "Skip" }
            },
            "urgent": {
                "type": "bool",
                "instructions": "Needs attention today?"
            }
        })
    }

    #[test]
    fn parses_single_and_batch_requests_and_preserves_domain_state_fields() {
        let single = parse_request(json!({ "state": { "subject": "Hi" }, "questions": sample_questions() }).as_object().unwrap()).unwrap();
        assert!(!single.batch);
        assert_eq!(single.items.len(), 1);
        assert_eq!(single.questions["urgent"]["criteria"], json!({ "true": "", "false": "" }));

        // A GitHub issue item with its own `"state": "open"` field is kept intact, not unwrapped.
        let batch = parse_request(
            json!({
                "items": [
                    { "id": 1, "title": "Bug", "state": "open" },
                    { "state": { "caption": "Receipt" }, "images": [{ "type": "image", "data": "AAAA", "mimeType": "image/png" }] }
                ],
                "questions": sample_questions(),
            })
            .as_object()
            .unwrap(),
        )
        .unwrap();
        assert!(batch.batch);
        assert_eq!(batch.items[0].state, json!({ "id": 1, "title": "Bug", "state": "open" }));
        assert!(batch.items[0].images.is_empty());
        assert_eq!(batch.items[1].state, json!({ "caption": "Receipt" }));
        assert_eq!(batch.items[1].images.len(), 1);
    }

    #[test]
    fn rejects_invalid_questions_and_shapes() {
        for bad in [
            json!({ "questions": sample_questions() }),
            json!({ "state": {}, "items": [{}], "questions": sample_questions() }),
            json!({ "state": {}, "questions": {} }),
            json!({ "state": {}, "questions": { "q": { "type": "choice", "instructions": "Pick", "criteria": { "only": "one" } } } }),
            json!({ "state": {}, "questions": { "q": { "type": "score", "instructions": "Rate", "criteria": ["one"] } } }),
            json!({ "state": {}, "questions": { "q": { "type": "weird", "instructions": "Huh" } } }),
        ] {
            assert!(parse_request(bad.as_object().unwrap()).is_err(), "{bad}");
        }
    }

    #[test]
    fn accepts_more_than_200_items_and_more_than_64_questions() {
        let items: Vec<Value> = (0..250).map(|i| json!({ "id": i, "subject": format!("Item {i}") })).collect();
        let mut questions = Map::new();
        for i in 0..70 {
            questions.insert(format!("q{i}"), json!({ "type": "bool", "instructions": format!("Check {i}?") }));
        }
        let req = parse_request(json!({ "items": items, "questions": questions }).as_object().unwrap()).unwrap();
        assert!(req.batch);
        assert_eq!(req.items.len(), 250);
        assert_eq!(req.questions.len(), 70);
    }
}
