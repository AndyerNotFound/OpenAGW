//! Error bodies and response helpers — `sendError` / `sendJson` in `../router.js`.
//!
//! The body shape depends on the dialect the *client* speaks, because each SDK parses its own
//! error envelope: an OpenAI client looks at `{"error":{"message":…,"type":…,"code":…}}`, a
//! Claude client at `{"type":"error","error":{…}}`, a Gemini client at `{"error":{…}}`.

use bytes::Bytes;
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Full};
use hyper::Response;
use serde_json::{Map, Value};

use agw_core::Dialect;

use crate::Resp;

/// An in-memory body, boxed so every handler returns the same response type.
pub fn body(bytes: impl Into<Bytes>) -> UnsyncBoxBody<Bytes, std::io::Error> {
    Full::new(bytes.into()).map_err(|never| match never {}).boxed_unsync()
}

pub fn empty(status: u16) -> Resp {
    let mut r = Response::new(body(Vec::new()));
    *r.status_mut() = hyper::StatusCode::from_u16(status).unwrap_or(hyper::StatusCode::OK);
    r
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
    let bytes = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    let mut builder = Response::builder().status(status).header("content-type", "application/json; charset=utf-8");
    if cors {
        builder = builder
            .header("access-control-allow-origin", "*")
            .header("access-control-allow-methods", "GET, POST, OPTIONS")
            .header("access-control-allow-headers", "*");
    }
    builder.body(body(bytes)).unwrap_or_else(|_| empty(500))
}

pub fn send_error(dialect: Dialect, status: u16, message: &str, cors: bool) -> Resp {
    json(status, &error_body(dialect, status, message), cors)
}

/// Plain body with a caller-chosen content type (passthrough of an upstream error page or a
/// converted JSON document).
pub fn raw(status: u16, content_type: &str, bytes: Vec<u8>) -> Resp {
    Response::builder()
        .status(status)
        .header("content-type", content_type)
        .body(body(bytes))
        .unwrap_or_else(|_| empty(500))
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
