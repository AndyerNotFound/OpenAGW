//! Error bodies and response helpers — `sendError` / `sendJson` in `../router.js`.
//!
//! The body shape depends on the dialect the *client* speaks, because each SDK parses its own
//! error envelope: an OpenAI client looking at `{"error":{"message":…,"type":…,"code":…}}`, a
//! Claude client at `{"type":"error","error":{…}}`, a Gemini client at `{"error":{…}}`.

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::Response;
use serde_json::{Map, Value};

use agw_core::Dialect;

use crate::Resp;

pub fn full(bytes: impl Into<Bytes>) -> crate::Resp {
    let body = Full::new(bytes.into()).map_err(|never| match never {}).boxed_unsync();
    Response::new(body)
}

pub fn error_body(dialect: Dialect, status: u16, message: &str) -> Value {
    let mut out = Map::new();
    match dialect {
        Dialect::Claude => {
            out.insert("type".to_string(), Value::String("error".to_string()));
            let mut inner = Map::new();
            inner.insert("type".to_string(), Value::String("api_error".to_string()));
            inner.insert("message".to_string(), Value::String(message.to_string()));
            out.insert("error".to_string(), Value::Object(inner));
        }
        Dialect::Gemini => {
            let mut inner = Map::new();
            inner.insert("code".to_string(), Value::from(status));
            inner.insert("message".to_string(), Value::String(message.to_string()));
            inner.insert("status".to_string(), Value::String("INTERNAL".to_string()));
            out.insert("error".to_string(), Value::Object(inner));
        }
        _ => {
            let mut inner = Map::new();
            inner.insert("message".to_string(), Value::String(message.to_string()));
            inner.insert("type".to_string(), Value::String("gateway_error".to_string()));
            inner.insert("code".to_string(), Value::String(status.to_string()));
            out.insert("error".to_string(), Value::Object(inner));
        }
    }
    Value::Object(out)
}

pub fn json(status: u16, value: &Value, cors: bool) -> Resp {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    let mut builder = Response::builder().status(status).header("content-type", "application/json; charset=utf-8");
    if cors {
        builder = builder
            .header("access-control-allow-origin", "*")
            .header("access-control-allow-methods", "GET, POST, OPTIONS")
            .header("access-control-allow-headers", "*");
    }
    builder.body(full(body)).unwrap_or_else(|_| Response::new(full(Vec::new())))
}

pub fn send_error(dialect: Dialect, status: u16, message: &str, cors: bool) -> Resp {
    json(status, &error_body(dialect, status, message), cors)
}

/// Plain body with a caller-chosen content type (passthrough of an upstream error page or a
/// converted JSON document).
pub fn raw(status: u16, content_type: &str, body: Vec<u8>) -> Resp {
    Response::builder()
        .status(status)
        .header("content-type", content_type)
        .body(full(body))
        .unwrap_or_else(|_| Response::new(full(Vec::new())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_shape_follows_the_client_dialect() {
        let openai = error_body(Dialect::OpenAi, 502, "boom");
        assert_eq!(openai["error"]["type"], "gateway_error");
        let claude = error_body(Dialect::Claude, 403, "no");
        assert_eq!(claude["type"], "error");
        assert_eq!(claude["error"]["type"], "api_error");
        let gemini = error_body(Dialect::Gemini, 429, "slow");
        assert_eq!(gemini["error"]["code"], 429);
    }
}
