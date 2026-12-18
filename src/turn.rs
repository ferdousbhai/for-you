//! Shared model/usage descriptors for decision classification and API status.
use serde_json::{Map, Value, json};

/// Token and cost accounting returned by a decision call.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub cost: f64,
}

impl Usage {
    pub fn add(&mut self, other: &Self) {
        self.input = self.input.saturating_add(other.input);
        self.output = self.output.saturating_add(other.output);
        self.cache_read = self.cache_read.saturating_add(other.cache_read);
        self.cache_write = self.cache_write.saturating_add(other.cache_write);
        self.cost += other.cost;
    }
}

/// Active decision model descriptor for `GET /api/config` and `state.json`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Answering {
    pub cloud: bool,
    pub runtime: Option<String>,
    pub name: Option<String>,
    pub context: Option<u64>,
    pub tier: Option<String>,
    pub chosen: Option<String>,
}

/// Encode `Answering` as JSON (`false` when unavailable).
pub fn model_json(chosen: Option<Answering>) -> Value {
    match chosen {
        Some(answering) => {
            let mut obj = Map::new();
            obj.insert("where".to_string(), json!(if answering.cloud { "cloud" } else { "local" }));
            if let Some(runtime) = answering.runtime {
                obj.insert("runtime".to_string(), json!(runtime));
            }
            obj.insert("name".to_string(), json!(answering.name));
            obj.insert("chosen".to_string(), json!(answering.chosen));
            if let Some(context) = answering.context {
                obj.insert("context".to_string(), json!(context));
            }
            if let Some(tier) = answering.tier {
                obj.insert("tier".to_string(), json!(tier));
            }
            Value::Object(obj)
        }
        None => json!(false),
    }
}
