//! Small helpers whose behaviour is pinned by `../util.js`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Number, Value};

/// `util.js: toText` — string stays, a content array joins its text parts with no separator.
pub fn to_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(parts) => {
            let mut out = String::new();
            for p in parts {
                if let Some(obj) = p.as_object() {
                    if obj.get("type").and_then(Value::as_str) == Some("text") {
                        if let Some(t) = obj.get("text").and_then(Value::as_str) {
                            out.push_str(t);
                        }
                    }
                }
            }
            out
        }
        Value::Null => String::new(),
        _ => String::new(),
    }
}

/// `util.js: normStop` — null/absent stays `None`, an empty array collapses to `None`.
pub fn norm_stop(v: Option<&Value>) -> Option<Vec<String>> {
    match v {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => {
            if items.is_empty() {
                None
            } else {
                Some(items.iter().map(js_string).collect())
            }
        }
        Some(other) => Some(vec![js_string(other)]),
    }
}

/// `String(x)` for the scalar types that reach it. Objects/arrays fall back to their JSON text,
/// which is the closest thing to `String([object Object])` that keeps information.
pub fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::Null => "null".to_string(),
        other => other.to_string(),
    }
}

/// JavaScript truthiness (`!!x`) as used by every `!!body.stream` in the Node code.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// `util.js: safeParse` — absent key, invalid JSON and `null` all read as "no value".
pub fn safe_parse(s: &str) -> Option<Value> {
    match serde_json::from_str::<Value>(s) {
        Ok(Value::Null) | Err(_) => None,
        Ok(v) => Some(v),
    }
}

/// Build a JSON object while keeping the insertion order of the Node object literal it replaces.
#[derive(Default, Debug, Clone)]
pub struct Obj(Map<String, Value>);

impl Obj {
    pub fn new() -> Self {
        Obj(Map::new())
    }

    pub fn set(&mut self, key: &str, value: Value) -> &mut Self {
        self.0.insert(key.to_string(), value);
        self
    }

    pub fn set_opt(&mut self, key: &str, value: Option<Value>) -> &mut Self {
        if let Some(v) = value {
            self.0.insert(key.to_string(), v);
        }
        self
    }

    pub fn set_str(&mut self, key: &str, value: &str) -> &mut Self {
        self.set(key, Value::String(value.to_string()))
    }

    pub fn set_num(&mut self, key: &str, value: i64) -> &mut Self {
        self.set(key, Value::Number(Number::from(value)))
    }

    pub fn set_bool(&mut self, key: &str, value: bool) -> &mut Self {
        self.set(key, Value::Bool(value))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn has(&self, key: &str) -> bool {
        self.0.contains_key(key)
    }

    pub fn build(&self) -> Value {
        Value::Object(self.0.clone())
    }
}

/// Quoted string for embedding in hand-built JSON fragments.
pub fn quote(s: &str) -> String {
    Value::String(s.to_string()).to_string()
}

pub fn now_sec() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

static ID_SEQ: AtomicU64 = AtomicU64::new(0);

/// Opaque identifier with the same shape as `util.js: randId` (prefix + 20 hex chars).
///
/// The Node build used 10 random bytes; a monotonically mixed counter keeps the ids unique
/// per process without pulling a CSPRNG into the pure core. Nothing routes on these ids.
pub fn rand_id(prefix: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let seq = ID_SEQ.fetch_add(1, Ordering::Relaxed);
    let a = nanos ^ (seq.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let b = a.rotate_left(17) ^ seq.wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
    format!("{prefix}{a:016x}{b:04x}")
}

/// JSON text for `f64`, printing integral values without a trailing `.0` (like `JSON.stringify`).
pub fn json_number(f: f64) -> Value {
    if f.is_finite() && f.fract() == 0.0 && f.abs() < 9.0e15 {
        Value::Number(Number::from(f as i64))
    } else {
        Number::from_f64(f).map(Value::Number).unwrap_or(Value::Null)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn to_text_flattens_only_text_parts() {
        assert_eq!(to_text(&json!("hi")), "hi");
        assert_eq!(
            to_text(&json!([{"type": "text", "text": "a"}, {"type": "image_url", "image_url": {"url": "x"}}, {"type": "text", "text": "b"}])),
            "ab"
        );
        assert_eq!(to_text(&Value::Null), "");
    }

    #[test]
    fn norm_stop_matches_js() {
        assert_eq!(norm_stop(None), None);
        assert_eq!(norm_stop(Some(&json!(null))), None);
        assert_eq!(norm_stop(Some(&json!([]))), None);
        assert_eq!(norm_stop(Some(&json!("x"))), Some(vec!["x".to_string()]));
        assert_eq!(norm_stop(Some(&json!(["a", 1]))), Some(vec!["a".to_string(), "1".to_string()]));
    }

    #[test]
    fn truthy_matches_javascript() {
        assert!(!truthy(&json!(0)));
        assert!(!truthy(&json!("")));
        assert!(truthy(&json!("false")));
        assert!(truthy(&json!({})));
    }

    #[test]
    fn integral_floats_serialise_without_dot_zero() {
        assert_eq!(json_number(4096.0).to_string(), "4096");
        assert_eq!(json_number(0.5).to_string(), "0.5");
    }

    #[test]
    fn ids_are_unique_and_prefixed() {
        let a = rand_id("call_");
        let b = rand_id("call_");
        assert!(a.starts_with("call_"));
        assert_ne!(a, b);
    }
}
