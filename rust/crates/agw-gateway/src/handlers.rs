//! Request handling: whitelist, dispatch, auth, failover, conversion, passthrough.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::{Method, Request as HttpRequest, Response};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio_stream::wrappers::UnboundedReceiverStream;
use tokio_stream::StreamExt;

use agw_config::{Channel, Config};
use agw_core::dialect;
use agw_core::sse::{decode_data_lines, SseParser};
use agw_core::stream::StreamParser;
use agw_core::writer::{ClientSink, ClientWriter};
use agw_core::Dialect;

use crate::auth::{self, AuthError};
use crate::endpoints::complete_path;
use crate::errors::{self, send_error};
use crate::route::pick_channels;
use crate::state::Gateway;
use crate::upstream::{self, Api, BuildInput};
use crate::{log, Resp};

const SAME_RETRYABLE: [u16; 7] = [408, 429, 500, 502, 503, 504, 529];
const RETRYABLE: [u16; 11] = [401, 403, 408, 409, 425, 429, 500, 502, 503, 504, 529];

/// Streaming sink towards hyper; `write` never blocks, which is the documented round-1 tradeoff.
struct ChannelSink(mpsc::UnboundedSender<String>);

impl ClientSink for ChannelSink {
    fn write(&mut self, text: &str) {
        let _ = self.0.send(text.to_string());
    }

    fn end(&mut self) {}
}

#[allow(clippy::large_enum_variant)]
enum Step {
    Success(reqwest::Response),
    /// Connection-level failure or an HTML page pretending to be a success: retry this channel.
    RetrySame(String),
    /// Retryable status: the caller spends the same-channel budget, then switches.
    RetryNext {
        status: u16,
        message: String,
        retry_after_ms: Option<u64>,
        same_channel_ok: bool,
    },
    /// Not retryable: the upstream's own status and body go to the client unchanged.
    Passthrough {
        status: u16,
        content_type: String,
        body: Vec<u8>,
    },
}

impl Gateway {
    pub async fn handle(self: Arc<Self>, req: HttpRequest<Incoming>) -> Resp {
        let (parts, body) = req.into_parts();
        let cfg = self.config();
        let cors = cfg.bool_of("cors");
        let method = parts.method.clone();
        let raw_path = parts.uri.path().to_string();
        let query = parts.uri.query().unwrap_or("").to_string();

        if method == Method::OPTIONS {
            let mut r = errors::empty(204);
            r.headers_mut().insert("access-control-allow-origin", "*".parse().unwrap());
            r.headers_mut().insert("access-control-allow-methods", "GET, POST, OPTIONS".parse().unwrap());
            r.headers_mut().insert("access-control-allow-headers", "*".parse().unwrap());
            return r;
        }

        let path = complete_path(&raw_path);
        if !is_public(&path) {
            return send_error(Dialect::OpenAi, 404, &format!("not found: {} {path}", method.as_str()), cors);
        }

        // ---- model list (both dialects)
        if method == Method::GET && (path == "/v1/models" || path == "/v1beta/models") {
            let gemini = path == "/v1beta/models";
            let authed = match auth::check_auth(&cfg, &parts.headers, query_param(&query, "key").as_deref()) {
                Ok(a) => a,
                Err(e) => return send_error(dialect_of(&path), e.status, &e.message, cors),
            };
            let channels: Vec<Channel> =
                cfg.channels().into_iter().filter(|c| auth::allows(&authed.key.channels, &c.name)).collect();
            return errors::json(200, &models_payload(&channels, gemini), cors);
        }

        // ---- conversation endpoints
        if let Some((client, api, url_model)) = conversation_target(&path) {
            if method != Method::POST {
                return send_error(client, 404, &format!("not found: {} {path}", method.as_str()), cors);
            }
            let body = match read_limited(body, cfg.i64_of("maxBodyBytes").max(1024) as usize).await {
                Ok(b) => b,
                Err(msg) => return send_error(client, 400, &msg, cors),
            };
            let alt_sse = query_param(&query, "alt").as_deref() == Some("sse");
            let force_stream = path.ends_with(":streamGenerateContent");
            return self.converse(cfg, client, api, url_model, body, parts.headers, alt_sse, force_stream, cors).await;
        }

        // ---- everything else under /v1 is forwarded verbatim (files, batches, images, …)
        if method == Method::POST && path.starts_with("/v1/") {
            let body = match read_limited(body, cfg.i64_of("maxBodyBytes").max(1024) as usize).await {
                Ok(b) => b,
                Err(msg) => return send_error(Dialect::OpenAi, 400, &msg, cors),
            };
            return self.passthrough(cfg, path, query, body, parts.headers, cors).await;
        }

        send_error(Dialect::OpenAi, 404, &format!("not found: {} {path}", method.as_str()), cors)
    }

    #[allow(clippy::too_many_arguments)]
    async fn converse(
        &self,
        cfg: Arc<Config>,
        client: Dialect,
        api: Api,
        url_model: Option<String>,
        body: Vec<u8>,
        headers: hyper::HeaderMap,
        alt_sse: bool,
        force_stream: bool,
        cors: bool,
    ) -> Resp {
        let value: Value = match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(_) => return send_error(client, 400, "bad json", cors),
        };
        let mut canonical = dialect::parse_request(&value, client, url_model.as_deref());
        if force_stream {
            canonical.stream = true;
        }

        let authed = match check(&cfg, &headers, None) {
            Ok(a) => a,
            Err(e) => return send_error(client, e.status, &e.message, cors),
        };
        if !auth::allows_model(&authed.key, &[&canonical.model]) {
            return send_error(client, 403, &format!("此卡密不允许调用模型: {}", canonical.model), cors);
        }

        let forced = crate::route::forced_channel(&cfg, headers.get("x-agw-channel").and_then(|v| v.to_str().ok()));
        let sticky_key = format!("{}|{}", authed.key.key, canonical.model);
        let prefer = self.sticky_for(&sticky_key);
        let candidates = pick_channels(&cfg, self, &canonical.model, forced.as_deref(), prefer.as_deref());
        if candidates.is_empty() {
            return send_error(client, 503, &format!("没有可用渠道提供模型: {}", canonical.model), cors);
        }

        let conn_retry = cfg.i64_of("connRetry").max(0);
        let retry_same = cfg.get("retrySame").and_then(Value::as_i64).unwrap_or(1).max(0);
        let connect_timeout = Duration::from_millis(cfg.i64_of("connectTimeout").max(1) as u64);
        let response_timeout = Duration::from_millis(cfg.i64_of("responseTimeout").max(1) as u64);
        let stream = canonical.stream;
        // `openai` is one channel type but two client surfaces: a Responses client needs the
        // Responses envelope and writers, not the Chat Completions ones.
        let client_out = if client == Dialect::OpenAi && api == Api::Responses { Dialect::Responses } else { client };

        let mut attempt = 0usize;
        let mut last_status = 0u16;
        let mut last_msg = String::new();

        'candidates: while attempt < candidates.len() {
            let candidate = candidates[attempt].clone();
            let ch = candidate.channel.clone();
            attempt += 1;

            let input = BuildInput {
                client,
                client_api: api,
                canonical: &canonical,
                upstream_model: &candidate.upstream_model,
                client_body: &value,
                alt_sse,
                client_anthropic_version: headers.get("anthropic-version").and_then(|v| v.to_str().ok()),
            };
            let plan = upstream::build(&cfg, &ch, &input);
            // The privacy filter is not ported yet, so a same-wire body always travels
            // verbatim: routing it through the hub without filtering would only drop fields.
            let direct = upstream::same_wire(&input, &ch);

            let client_http = match self.clients.get(ch.proxy.as_ref(), ch.insecure, connect_timeout) {
                Ok(c) => c,
                Err(e) => {
                    last_status = 502;
                    last_msg = format!("client build failed: {e}");
                    continue;
                }
            };

            let mut conn_left = conn_retry;
            let mut same_left = retry_same;

            loop {
                if ch.delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(ch.delay_ms.min(120_000))).await;
                }
                let mut builder = client_http.post(&plan.url).body(plan.body.clone());
                for (k, v) in &plan.headers {
                    builder = builder.header(k.as_str(), v.as_str());
                }

                let step = match builder.send().await {
                    Err(e) => {
                        self.breaker_fail(&cfg, &ch.name);
                        let msg = format!("upstream request failed: {e}");
                        if agw_net::is_conn_err(&e) {
                            Step::RetrySame(msg)
                        } else {
                            Step::RetryNext { status: 502, message: msg, retry_after_ms: None, same_channel_ok: false }
                        }
                    }
                    Ok(resp) => classify(resp).await,
                };

                match step {
                    Step::RetrySame(why) => {
                        last_status = 502;
                        last_msg = why.clone();
                        if conn_left > 0 {
                            conn_left -= 1;
                            let wait = 400 * (conn_retry - conn_left + 1);
                            log::info(&format!("[RETRY] {why} → 同渠道重试 ({}/{conn_retry})", conn_retry - conn_left));
                            tokio::time::sleep(Duration::from_millis(wait as u64)).await;
                            continue;
                        }
                        if attempt < candidates.len() {
                            log::err(&format!("[ERR] {why} → 切换渠道"));
                            continue 'candidates;
                        }
                        return send_error(client, 502, &last_msg, cors);
                    }
                    Step::RetryNext { status, message, retry_after_ms, same_channel_ok } => {
                        last_status = status;
                        last_msg = message.clone();
                        if same_channel_ok && same_left > 0 {
                            same_left -= 1;
                            let exp = (retry_same - same_left - 1).clamp(0, 6) as u32;
                            let wait =
                                retry_after_ms.map(|ms| ms.min(15_000)).unwrap_or_else(|| (400u64 << exp).min(15_000));
                            log::info(&format!(
                                "[RETRY] status={status} → 同渠道重试 {wait}ms ({}/{retry_same})",
                                retry_same - same_left
                            ));
                            tokio::time::sleep(Duration::from_millis(wait)).await;
                            continue;
                        }
                        if attempt < candidates.len() {
                            log::info(&format!("[RETRY] status={status} → 切换渠道"));
                            continue 'candidates;
                        }
                        return send_error(client, status, &last_msg, cors);
                    }
                    Step::Passthrough { status, content_type, body } => {
                        let mut r = errors::raw(status, &content_type, body);
                        r.headers_mut().insert("x-ai-gateway-channel", header_value(&ch.name));
                        return r;
                    }
                    Step::Success(resp) => {
                        self.remember_sticky(sticky_key.clone(), ch.name.clone());
                        self.breaker_reset(&ch.name);
                        return self
                            .respond(
                                &ch,
                                resp,
                                client_out,
                                api,
                                &canonical.model,
                                direct,
                                stream,
                                alt_sse,
                                response_timeout,
                            )
                            .await;
                    }
                }
            }
        }

        send_error(client, if last_status >= 400 { last_status } else { 502 }, &last_msg, cors)
    }

    #[allow(clippy::too_many_arguments)]
    async fn respond(
        &self,
        ch: &Channel,
        resp: reqwest::Response,
        client: Dialect,
        api: Api,
        model: &str,
        direct: bool,
        stream: bool,
        alt_sse: bool,
        response_timeout: Duration,
    ) -> Resp {
        let content_type =
            resp.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("application/json").to_string();
        let upstream_dialect =
            if upstream::up_api(ch, api) == Api::Responses { Dialect::Responses } else { ch.dialect };

        if direct {
            if stream {
                let mut r = stream_raw(resp, &content_type);
                r.headers_mut().insert("x-ai-gateway-channel", header_value(&ch.name));
                return r;
            }
            let bytes = match resp.bytes().await {
                Ok(b) => b,
                Err(e) => return send_error(client, 502, &format!("upstream read failed: {e}"), true),
            };
            let mut r = errors::raw(200, &content_type, bytes.to_vec());
            r.headers_mut().insert("x-ai-gateway-channel", header_value(&ch.name));
            return r;
        }

        if stream {
            let (tx, rx) = mpsc::unbounded_channel::<String>();
            let gemini_array = client == Dialect::Gemini && !alt_sse;
            let model = model.to_string();
            tokio::spawn(async move {
                relay_stream(resp, upstream_dialect, client, &model, gemini_array, response_timeout, tx).await;
            });
            let body = StreamBody::new(
                UnboundedReceiverStream::new(rx).map(|s| Ok::<_, std::io::Error>(Frame::data(Bytes::from(s)))),
            )
            .boxed_unsync();
            return Response::builder()
                .status(200)
                .header("content-type", "text/event-stream; charset=utf-8")
                .header("cache-control", "no-store")
                .header("x-ai-gateway-channel", header_value(&ch.name))
                .body(body)
                .unwrap_or_else(|_| errors::raw(500, "text/plain", Vec::new()));
        }

        let bytes = match resp.bytes().await {
            Ok(b) => b,
            Err(e) => return send_error(client, 502, &format!("upstream read failed: {e}"), true),
        };
        let json_body: Value = match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(_) => {
                let text = String::from_utf8_lossy(&bytes).chars().take(200).collect::<String>();
                return send_error(client, 502, &format!("upstream returned non-JSON: {text}"), true);
            }
        };
        let parsed = dialect::parse_response(&json_body, upstream_dialect);
        let out = dialect::build_client_response(&parsed, client, model);
        let mut r = errors::json(200, &out, true);
        r.headers_mut().insert("x-ai-gateway-channel", header_value(&ch.name));
        r
    }

    async fn passthrough(
        &self,
        cfg: Arc<Config>,
        path: String,
        query: String,
        body: Vec<u8>,
        headers: hyper::HeaderMap,
        cors: bool,
    ) -> Resp {
        let authed = match check(&cfg, &headers, None) {
            Ok(a) => a,
            Err(e) => return send_error(Dialect::OpenAi, e.status, &e.message, cors),
        };
        let _ = authed;
        let candidates = pick_channels(&cfg, self, "", None, None);
        let Some(candidate) = candidates.first().cloned() else {
            return send_error(Dialect::OpenAi, 503, "没有可用渠道", cors);
        };
        let ch = candidate.channel;

        let suffix = match ch.path.as_deref() {
            Some(locked) => locked.to_string(),
            None => {
                if query.is_empty() {
                    path
                } else {
                    format!("{path}?{query}")
                }
            }
        };
        let url = upstream::join_url(&ch.base_url, &suffix);
        let connect = Duration::from_millis(cfg.i64_of("connectTimeout").max(1) as u64);
        let http = match self.clients.get(ch.proxy.as_ref(), ch.insecure, connect) {
            Ok(c) => c,
            Err(e) => return send_error(Dialect::OpenAi, 502, &format!("client build failed: {e}"), cors),
        };

        let mut builder = http.post(&url).body(body);
        builder = builder.header("content-type", "application/json");
        match ch.dialect {
            Dialect::OpenAi | Dialect::Responses => {
                builder = builder.header("authorization", format!("Bearer {}", ch.api_key));
            }
            Dialect::Claude => {
                builder = builder.header("x-api-key", ch.api_key.as_str());
                let v = ch.anthropic_version.clone().unwrap_or_else(|| "2023-06-01".to_string());
                builder = builder.header("anthropic-version", v);
            }
            Dialect::Gemini => {
                builder = builder.header("x-goog-api-key", ch.api_key.as_str());
            }
        }

        match builder.send().await {
            Err(e) => send_error(Dialect::OpenAi, 502, &format!("upstream request failed: {e}"), cors),
            Ok(resp) => {
                let status = resp.status().as_u16();
                let ct = resp
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("application/json")
                    .to_string();
                let mut r = stream_raw(resp, &ct);
                *r.status_mut() = hyper::StatusCode::from_u16(status).unwrap_or(hyper::StatusCode::BAD_GATEWAY);
                r.headers_mut().insert("x-ai-gateway-channel", header_value(&ch.name));
                r
            }
        }
    }
}

fn check(cfg: &Config, headers: &hyper::HeaderMap, token: Option<&str>) -> Result<auth::Authed, AuthError> {
    auth::check_auth(cfg, headers, token)
}

/// One upstream exchange, classified into what the retry loop can act on.
async fn classify(resp: reqwest::Response) -> Step {
    let status = resp.status().as_u16();
    let content_type = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();

    if status < 400 && content_type.to_ascii_lowercase().contains("text/html") {
        let body = resp.bytes().await.map(|b| b.to_vec()).unwrap_or_default();
        let text = String::from_utf8_lossy(&body).chars().take(200).collect::<String>();
        return Step::RetrySame(format!(
            "upstream returned HTML instead of data (content-type: {content_type}): {text}"
        ));
    }

    if status >= 400 && SAME_RETRYABLE.contains(&status) {
        let retry_after_ms = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(|secs| secs * 1000);
        let body = resp.bytes().await.map(|b| b.to_vec()).unwrap_or_default();
        let text = String::from_utf8_lossy(&body).chars().take(300).collect::<String>();
        return Step::RetryNext {
            status,
            message: format!("渠道返回 {status}: {text}"),
            retry_after_ms,
            same_channel_ok: true,
        };
    }

    if status >= 400 && RETRYABLE.contains(&status) {
        return Step::RetryNext {
            status,
            message: format!("渠道返回 {status}"),
            retry_after_ms: None,
            same_channel_ok: false,
        };
    }

    if status >= 400 {
        let body = resp.bytes().await.map(|b| b.to_vec()).unwrap_or_default();
        return Step::Passthrough { status, content_type, body };
    }

    Step::Success(resp)
}

fn stream_raw(resp: reqwest::Response, content_type: &str) -> Resp {
    let stream = resp.bytes_stream().map(|r| r.map(Frame::data).map_err(|e| std::io::Error::other(e.to_string())));
    let body = StreamBody::new(stream).boxed_unsync();
    Response::builder()
        .status(200)
        .header("content-type", content_type)
        .header("cache-control", "no-store")
        .body(body)
        .unwrap_or_else(|_| errors::raw(502, "text/plain", Vec::new()))
}

/// Upstream SSE → canonical events → the client's dialect, one event at a time.
async fn relay_stream(
    resp: reqwest::Response,
    upstream: Dialect,
    client: Dialect,
    model: &str,
    gemini_array: bool,
    timeout: Duration,
    tx: mpsc::UnboundedSender<String>,
) {
    let mut sink = ChannelSink(tx.clone());
    let mut writer = ClientWriter::new(client, model, gemini_array);
    let mut parser = StreamParser::new(upstream);
    let mut sse = SseParser::new();
    let mut body = resp.bytes_stream();

    loop {
        let next = tokio::time::timeout(timeout, body.next()).await;
        let chunk = match next {
            Ok(Some(Ok(c))) => c,
            Ok(Some(Err(e))) => {
                log::err(&format!("[stream] upstream read failed: {e}"));
                break;
            }
            Ok(None) => break,
            Err(_) => {
                log::err("[stream] upstream idle timeout");
                break;
            }
        };
        sse.push(&chunk, &mut |ev| {
            for payload in decode_data_lines(&ev) {
                let t = payload.trim();
                if t.is_empty() || t == "[DONE]" {
                    continue;
                }
                let Ok(json) = serde_json::from_str::<Value>(t) else { continue };
                for event in parser.handle(&json) {
                    writer.on_event(&event, &mut sink);
                }
            }
        });
    }
    sse.end(&mut |ev| {
        for payload in decode_data_lines(&ev) {
            let t = payload.trim();
            if t.is_empty() || t == "[DONE]" {
                continue;
            }
            if let Ok(json) = serde_json::from_str::<Value>(t) {
                for event in parser.handle(&json) {
                    writer.on_event(&event, &mut sink);
                }
            }
        }
    });
    for event in parser.finish() {
        writer.on_event(&event, &mut sink);
    }
}

fn is_public(path: &str) -> bool {
    path == "/v1"
        || path.starts_with("/v1/")
        || path == "/v1beta"
        || path.starts_with("/v1beta/")
        || path == "/user"
        || path.starts_with("/user/")
        || path == "/plugins"
        || path.starts_with("/plugins/")
        || path == "/api/app"
        || path.starts_with("/api/app/")
}

fn dialect_of(path: &str) -> Dialect {
    if path.starts_with("/v1beta") || path.starts_with("/models") {
        Dialect::Gemini
    } else if path.starts_with("/messages") || path == "/v1/messages" {
        Dialect::Claude
    } else {
        Dialect::OpenAi
    }
}

fn query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == key {
            return Some(percent_decode(v));
        }
    }
    None
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
                out.push(b[i]);
                i += 1;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `/<version>/models/<model>:<action>` — the model segment itself may contain colons
/// (composite `instance:channel:model` ids), so the action is split off at the LAST colon.
fn conversation_target(path: &str) -> Option<(Dialect, Api, Option<String>)> {
    if path == "/v1/chat/completions" || path == "/chat/completions" {
        return Some((Dialect::OpenAi, Api::Chat, None));
    }
    if path == "/v1/responses" || path == "/responses" {
        return Some((Dialect::OpenAi, Api::Responses, None));
    }
    if path == "/v1/messages" || path == "/messages" {
        return Some((Dialect::Claude, Api::Chat, None));
    }
    for prefix in ["/v1beta/models/", "/v1alpha/models/", "/v1/models/"] {
        if let Some(rest) = path.strip_prefix(prefix) {
            let Some((model, action)) = rest.rsplit_once(':') else { continue };
            if matches!(action, "generateContent" | "streamGenerateContent" | "countTokens") {
                return Some((Dialect::Gemini, Api::Chat, Some(percent_decode(model))));
            }
        }
    }
    None
}

/// Header values must be Latin-1; a CJK channel name would otherwise make the header invalid.
fn header_value(name: &str) -> hyper::header::HeaderValue {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        let cp = ch as u32;
        if (0x20..=0x7e).contains(&cp) {
            out.push(ch);
        } else {
            let mut buf = [0u8; 4];
            for b in ch.encode_utf8(&mut buf).bytes() {
                out.push_str(&format!("%{b:02X}"));
            }
        }
    }
    hyper::header::HeaderValue::from_str(&out).unwrap_or_else(|_| hyper::header::HeaderValue::from_static("unknown"))
}

fn models_payload(channels: &[Channel], gemini: bool) -> Value {
    let mut ids: Vec<String> = Vec::new();
    for ch in channels {
        if let Some(models) = &ch.models {
            for m in models {
                if !ids.contains(m) {
                    ids.push(m.clone());
                }
            }
        }
        if let Some(map) = &ch.model_map {
            for key in map.keys() {
                if !ids.contains(key) {
                    ids.push(key.clone());
                }
            }
        }
    }
    if gemini {
        let models: Vec<Value> = ids
            .iter()
            .map(|m| {
                json!({
                    "name": format!("models/{m}"),
                    "displayName": m,
                    "supportedGenerationMethods": ["generateContent", "streamGenerateContent", "countTokens"],
                })
            })
            .collect();
        json!({ "models": models })
    } else {
        let data: Vec<Value> = ids
            .iter()
            .map(|m| {
                json!({
                    "id": m,
                    "object": "model",
                    "type": "model",
                    "created": 1700000000,
                    "owned_by": "openagw",
                    "display_name": m,
                })
            })
            .collect();
        json!({ "object": "list", "data": data })
    }
}

async fn read_limited(body: Incoming, limit: usize) -> Result<Vec<u8>, String> {
    let mut out: Vec<u8> = Vec::new();
    let mut body = body;
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|e| format!("request body read failed: {e}"))?;
        if let Some(data) = frame.data_ref() {
            out.extend_from_slice(data);
            if out.len() > limit {
                return Err("request body too large".to_string());
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversation_endpoints_are_recognised() {
        assert_eq!(conversation_target("/v1/chat/completions").unwrap().0, Dialect::OpenAi);
        assert_eq!(conversation_target("/v1/messages").unwrap().0, Dialect::Claude);
        let (d, _, model) = conversation_target("/v1beta/models/gemini-2.5-pro:streamGenerateContent").unwrap();
        assert_eq!(d, Dialect::Gemini);
        assert_eq!(model.as_deref(), Some("gemini-2.5-pro"));
    }

    #[test]
    fn composite_model_ids_survive_the_colon_split() {
        let (_, _, model) = conversation_target("/v1beta/models/inst:chan:model:generateContent").unwrap();
        assert_eq!(model.as_deref(), Some("inst:chan:model"));
    }

    #[test]
    fn whitelist_closes_gateway_paths() {
        assert!(is_public("/v1/chat/completions"));
        assert!(!is_public("/health"));
        assert!(!is_public("/status"));
        assert!(!is_public("/admin"));
    }

    #[test]
    fn query_values_are_percent_decoded() {
        assert_eq!(query_param("a=1&key=sk%2Fx", "key").as_deref(), Some("sk/x"));
        assert_eq!(query_param("alt=sse", "alt").as_deref(), Some("sse"));
        assert_eq!(query_param("", "key"), None);
    }

    #[test]
    fn non_ascii_channel_names_are_header_safe() {
        let v = header_value("渠道一");
        assert!(v.to_str().unwrap().starts_with('%'));
    }

    #[test]
    fn model_list_deduplicates_across_channels() {
        let cfg = Config::from_value(
            json!({"channels":[
                {"name":"a","type":"openai","baseUrl":"https://a","apiKey":"k","models":["m1","m2"]},
                {"name":"b","type":"openai","baseUrl":"https://b","apiKey":"k","models":["m2"],"modelMap":{"alias":"m2"}}
            ]}),
            std::path::PathBuf::from("/tmp/c.json"),
        );
        let payload = models_payload(&cfg.channels(), false);
        let ids: Vec<&str> = payload["data"].as_array().unwrap().iter().map(|v| v["id"].as_str().unwrap()).collect();
        assert_eq!(ids, vec!["m1", "m2", "alias"]);
    }
}
