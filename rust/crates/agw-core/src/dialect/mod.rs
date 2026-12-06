//! Dialect conversion entry points.
//!
//! Four dialects, nine conversion pairs: every request is parsed into [`Request`] by the
//! dialect it arrived in, and every upstream body is built from [`Request`] by the dialect
//! the channel speaks. Responses make the same trip in reverse, and streaming goes through
//! [`crate::stream`] / [`crate::writer`] with the same canonical events.
//!
//! The pass-through rule from `../convert.js` is preserved: a field the parser did not
//! interpret is parked in [`Request::extra`], and if the upstream channel speaks the client's
//! own dialect it is merged back verbatim — so a parameter this gateway has never heard of
//! still reaches the upstream untouched.

pub mod claude;
pub mod gemini;
pub mod openai;
pub mod responses;

use serde_json::{Map, Value};

use crate::ir::{Dialect, FinishReason, Request, Response, PARAM_FIELDS};

/// Fields the body builders own; `extra` must never overwrite them.
pub const BODY_CORE: &[&str] = &[
    "model",
    "messages",
    "input",
    "contents",
    "stream",
    "system",
    "instructions",
    "tools",
    "tool_choice",
];

/// Per-request knobs for building an upstream body.
#[derive(Clone, Copy, Debug)]
pub struct BuildOptions {
    /// `addUsage: false` on the channel suppresses `stream_options.include_usage`.
    pub add_usage: bool,
}

impl Default for BuildOptions {
    fn default() -> Self {
        BuildOptions { add_usage: true }
    }
}

pub fn parse_request(body: &Value, dialect: Dialect, url_model: Option<&str>) -> Request {
    match dialect {
        Dialect::OpenAi => openai::parse(body, url_model),
        Dialect::Claude => claude::parse(body, url_model),
        Dialect::Gemini => gemini::parse(body, url_model),
        Dialect::Responses => responses::parse(body, url_model),
    }
}

pub fn build_upstream_body(req: &Request, target: Dialect, opts: BuildOptions) -> Value {
    match target {
        Dialect::OpenAi => openai::build(req, opts),
        Dialect::Claude => claude::build(req),
        Dialect::Gemini => gemini::build(req),
        Dialect::Responses => responses::build(req),
    }
}

pub fn parse_response(body: &Value, dialect: Dialect) -> Response {
    match dialect {
        Dialect::OpenAi => openai::parse_response(body),
        Dialect::Claude => claude::parse_response(body),
        Dialect::Gemini => gemini::parse_response(body),
        Dialect::Responses => responses::parse_response(body),
    }
}

pub fn build_client_response(resp: &Response, dialect: Dialect, model: &str) -> Value {
    match dialect {
        Dialect::OpenAi => openai::build_response(resp, model),
        Dialect::Claude => claude::build_response(resp, model),
        Dialect::Gemini => gemini::build_response(resp, model),
        Dialect::Responses => responses::build_response(resp, model),
    }
}

// ---------------------------------------------------------------- shared plumbing

pub(crate) fn default_finish(map: Option<FinishReason>) -> FinishReason {
    map.unwrap_or(FinishReason::Stop)
}

/// Everything the parser did not consume rides along untouched.
pub(crate) fn collect_extra(body: &Value, consumed: &[&str]) -> Option<Map<String, Value>> {
    let obj = body.as_object()?;
    let mut out: Option<Map<String, Value>> = None;
    for (k, v) in obj {
        if k.starts_with('_') || consumed.contains(&k.as_str()) {
            continue;
        }
        out.get_or_insert_with(Map::new).insert(k.clone(), v.clone());
    }
    out
}

pub(crate) fn with_extra(mut req: Request, body: &Value, consumed: &[&str], dialect: Dialect) -> Request {
    req.client = dialect;
    req.extra = collect_extra(body, consumed);
    req
}

/// `pickParams`: lift the shared generation parameters the client sent.
pub(crate) fn pick_params(body: &Value, req: &mut Request) {
    let Some(obj) = body.as_object() else { return };
    for key in PARAM_FIELDS {
        if let Some(v) = obj.get(*key) {
            req.set_param(key, v.clone());
        }
    }
}

/// Re-merge the client's own fields — only when the channel speaks the same dialect.
pub(crate) fn merge_extra(body: &mut Value, req: &Request, dialect: Dialect) {
    if req.client != dialect {
        return;
    }
    let Some(extra) = &req.extra else { return };
    let Some(obj) = body.as_object_mut() else { return };
    for (k, v) in extra {
        if BODY_CORE.contains(&k.as_str()) || obj.contains_key(k) {
            continue;
        }
        obj.insert(k.clone(), v.clone());
    }
}

/// OpenAI model names that switched from `max_tokens` to `max_completion_tokens`.
pub(crate) fn uses_max_completion_tokens(model: &str) -> bool {
    let b = model.as_bytes();
    b.len() >= 2 && b[0] == b'o' && b[1].is_ascii_digit()
}
