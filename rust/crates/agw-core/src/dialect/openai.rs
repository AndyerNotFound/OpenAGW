//! OpenAI Chat Completions dialect — `openaiToCanonical`, `canonicalToOpenAIBody`,
//! `openaiRespToCanonical`, `canonicalToOpenAIResp` in `../convert.js`.

use serde_json::{Map, Value};

use super::{
    default_finish, merge_extra, pick_params, uses_max_completion_tokens, with_extra, BuildOptions,
};
use crate::ir::{Dialect, FinishReason, Message, Request, Response, Role, ToolCall, Usage};
use crate::util::{js_string, norm_stop, to_text, truthy, Obj};

const CONSUMED: &[&str] = &[
    "model",
    "stream",
    "messages",
    "temperature",
    "top_p",
    "max_tokens",
    "max_completion_tokens",
    "stop",
    "stream_options",
    "tools",
    "tool_choice",
    "reasoning",
    // PARAM_FIELDS
    "top_k",
    "presence_penalty",
    "frequency_penalty",
    "seed",
    "n",
    "logit_bias",
    "logprobs",
    "top_logprobs",
    "response_format",
    "parallel_tool_calls",
    "user",
    "metadata",
    "reasoning_effort",
    "thinking",
    "service_tier",
    "store",
    "safety_settings",
    "thinking_config",
];

pub fn parse(body: &Value, url_model: Option<&str>) -> Request {
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or(url_model)
        .unwrap_or("")
        .to_string();

    let mut req = Request::new(model, Dialect::OpenAi);
    req.stream = body.get("stream").map(truthy).unwrap_or(false);

    if let Some(list) = body.get("messages").and_then(Value::as_array) {
        for m in list {
            let Some(obj) = m.as_object() else { continue };
            let raw_role = obj.get("role").and_then(Value::as_str).unwrap_or("");

            if raw_role == "function" {
                let name = obj.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                let content = obj.get("content").cloned().unwrap_or(Value::Null);
                req.messages.push(
                    Message::new(Role::Tool, content_value(&content))
                        .with_name(Some(name.clone()))
                        .with_tool_call_id(Some(format!("call_fn_{name}"))),
                );
                continue;
            }

            let role = Role::parse(raw_role).unwrap_or(Role::User);
            let content = obj.get("content").map(content_value).unwrap_or(Value::String(String::new()));
            let mut msg = Message::new(role, content);
            if let Some(name) = obj.get("name") {
                msg.name = Some(js_string(name));
            }
            if let Some(id) = obj.get("tool_call_id") {
                msg.tool_call_id = Some(js_string(id));
            }
            if let Some(calls) = obj.get("tool_calls").and_then(Value::as_array) {
                msg.tool_calls = calls.iter().map(tool_call_from_openai).collect();
            }
            req.messages.push(msg);
        }
    }

    req.temperature = body.get("temperature").cloned();
    req.top_p = body.get("top_p").cloned();
    req.max_tokens = body
        .get("max_tokens")
        .or_else(|| body.get("max_completion_tokens"))
        .cloned();
    req.stop = norm_stop(body.get("stop"));
    req.tools = body
        .get("tools")
        .filter(|t| t.as_array().map(|a| !a.is_empty()).unwrap_or(false))
        .cloned();
    req.tool_choice = body.get("tool_choice").cloned();

    pick_params(body, &mut req);

    if req.param("reasoning_effort").is_none() {
        if let Some(effort) = body
            .get("reasoning")
            .and_then(|r| r.get("effort"))
            .filter(|v| !v.is_null())
        {
            req.set_param("reasoning_effort", effort.clone());
        }
    }

    with_extra(req, body, CONSUMED, Dialect::OpenAi)
}

/// `m.content == null ? '' : m.content`
fn content_value(v: &Value) -> Value {
    match v {
        Value::Null => Value::String(String::new()),
        other => other.clone(),
    }
}

fn tool_call_from_openai(tc: &Value) -> ToolCall {
    let id = tc.get("id").filter(|v| !v.is_null()).map(js_string);
    let function = tc.get("function");
    let name = function
        .and_then(|f| f.get("name"))
        .map(js_string)
        .filter(|s| !s.is_empty())
        .unwrap_or_default();
    let arguments = match function.and_then(|f| f.get("arguments")) {
        Some(v) if !v.is_null() => match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        },
        _ => "{}".to_string(),
    };
    ToolCall { id, name, arguments }
}

pub fn build(req: &Request, opts: BuildOptions) -> Value {
    let mut messages: Vec<Value> = Vec::new();
    for m in &req.messages {
        match m.role {
            Role::Assistant => {
                let content = match &m.content {
                    Value::String(s) => s.clone(),
                    other => to_text(other),
                };
                let has_tools = !m.tool_calls.is_empty();
                let mut out = Obj::new();
                out.set_str("role", "assistant");
                out.set(
                    "content",
                    if content.is_empty() && has_tools { Value::Null } else { Value::String(content) },
                );
                if has_tools {
                    out.set("tool_calls", Value::Array(m.tool_calls.iter().map(ToolCall::to_value).collect()));
                }
                if let Some(name) = &m.name {
                    out.set_str("name", name);
                }
                messages.push(out.build());
            }
            Role::Tool => {
                let mut out = Obj::new();
                out.set_str("role", "tool");
                out.set_str("tool_call_id", m.tool_call_id.as_deref().unwrap_or(""));
                out.set_str("content", &to_text(&m.content));
                if let Some(name) = &m.name {
                    out.set_str("name", name);
                }
                messages.push(out.build());
            }
            Role::System => {
                let mut out = Obj::new();
                out.set_str("role", "system");
                out.set_str("content", &to_text(&m.content));
                messages.push(out.build());
            }
            Role::User => {
                let content = match &m.content {
                    Value::Null => Value::String(String::new()),
                    Value::Array(parts) if parts.iter().all(is_text_part) => {
                        let mut s = String::new();
                        for p in parts {
                            s.push_str(p.get("text").and_then(Value::as_str).unwrap_or(""));
                        }
                        Value::String(s)
                    }
                    other => other.clone(),
                };
                let mut out = Obj::new();
                out.set_str("role", "user");
                out.set("content", content);
                messages.push(out.build());
            }
        }
    }
    if messages.is_empty() {
        let mut out = Obj::new();
        out.set_str("role", "user");
        out.set_str("content", " ");
        messages.push(out.build());
    }

    let mut body = Obj::new();
    body.set_str("model", &req.model);
    body.set("messages", Value::Array(messages));
    body.set_bool("stream", req.stream);
    body.set_opt("temperature", req.temperature.clone());
    body.set_opt("top_p", req.top_p.clone());
    if let Some(max) = &req.max_tokens {
        let key = if uses_max_completion_tokens(&req.model) { "max_completion_tokens" } else { "max_tokens" };
        body.set(key, max.clone());
    }
    if let Some(stop) = &req.stop {
        if !stop.is_empty() {
            body.set("stop", Value::Array(stop.iter().cloned().map(Value::String).collect()));
        }
    }
    if let Some(tools) = &req.tools {
        if tools.as_array().map(|a| !a.is_empty()).unwrap_or(false) {
            body.set("tools", tools.clone());
            if let Some(choice) = &req.tool_choice {
                body.set("tool_choice", choice.clone());
            }
        }
    }
    if req.stream && opts.add_usage {
        let mut so = Obj::new();
        so.set_bool("include_usage", true);
        body.set("stream_options", so.build());
    }
    for key in [
        "presence_penalty",
        "frequency_penalty",
        "seed",
        "n",
        "logit_bias",
        "logprobs",
        "top_logprobs",
        "response_format",
        "parallel_tool_calls",
        "user",
        "reasoning_effort",
        "service_tier",
        "store",
    ] {
        if let Some(v) = req.param(key) {
            if !v.is_null() {
                body.set(key, v.clone());
            }
        }
    }

    let mut built = body.build();
    merge_extra(&mut built, req, Dialect::OpenAi);
    built
}

fn is_text_part(p: &Value) -> bool {
    p.get("type").and_then(Value::as_str) == Some("text")
}

pub fn parse_response(j: &Value) -> Response {
    let choice = j
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .cloned()
        .unwrap_or(Value::Null);
    let message = choice.get("message").cloned().unwrap_or(Value::Null);

    let text = match message.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(_)) => to_text(message.get("content").unwrap()),
        _ => String::new(),
    };

    let reasoning = message
        .get("reasoning_content")
        .and_then(Value::as_str)
        .or_else(|| message.get("reasoning").and_then(Value::as_str))
        .map(str::to_string);

    let tool_calls: Vec<ToolCall> = message
        .get("tool_calls")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(tool_call_from_openai).collect())
        .unwrap_or_default();

    let finish = default_finish(
        choice
            .get("finish_reason")
            .and_then(Value::as_str)
            .and_then(FinishReason::from_openai),
    );

    let usage = j.get("usage").cloned().unwrap_or(Value::Null);
    let cached = usage
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let reasoning_tokens = usage
        .get("completion_tokens_details")
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);

    Response {
        text,
        reasoning,
        tool_calls,
        finish,
        usage: Usage {
            input: usage.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0),
            output: usage.get("completion_tokens").and_then(Value::as_u64).unwrap_or(0),
            cached,
            cache_read: Some(cached),
            cache_write: None,
            reasoning: reasoning_tokens,
        },
    }
}

pub fn openai_usage(u: &Usage) -> Value {
    let mut out = Obj::new();
    let input = u.input as i64;
    let output = u.output as i64;
    out.set_num("prompt_tokens", input);
    out.set_num("completion_tokens", output);
    out.set_num("total_tokens", input + output);
    let cached = u.effective_cached();
    if cached > 0 {
        let mut d = Obj::new();
        d.set_num("cached_tokens", cached as i64);
        out.set("prompt_tokens_details", d.build());
    }
    if u.reasoning > 0 {
        let mut d = Obj::new();
        d.set_num("reasoning_tokens", u.reasoning as i64);
        out.set("completion_tokens_details", d.build());
    }
    out.build()
}

pub fn build_response(resp: &Response, model: &str) -> Value {
    let mut message = Obj::new();
    message.set_str("role", "assistant");
    if resp.text.is_empty() {
        message.set("content", Value::Null);
    } else {
        message.set_str("content", &resp.text);
    }
    if let Some(reasoning) = &resp.reasoning {
        message.set_str("reasoning_content", reasoning);
    }
    if !resp.tool_calls.is_empty() {
        message.set("tool_calls", Value::Array(resp.tool_calls.iter().map(ToolCall::to_value).collect()));
    }
    if resp.text.is_empty() && resp.tool_calls.is_empty() {
        message.set_str("content", "");
    }

    let mut choice = Obj::new();
    choice.set_num("index", 0);
    choice.set("message", message.build());
    choice.set_str("finish_reason", resp.finish.as_str());

    let usage: Map<String, Value> = match openai_usage(&resp.usage) {
        Value::Object(m) => m,
        _ => Map::new(),
    };

    let mut out = Obj::new();
    out.set_str("id", &crate::util::rand_id("chatcmpl-"));
    out.set_str("object", "chat.completion");
    out.set_num("created", crate::util::now_sec() as i64);
    out.set_str("model", model);
    out.set("choices", Value::Array(vec![choice.build()]));
    out.set("usage", Value::Object(usage));
    out.build()
}
