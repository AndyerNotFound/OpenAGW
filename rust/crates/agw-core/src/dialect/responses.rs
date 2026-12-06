//! OpenAI Responses API dialect — `responsesToCanonical`, `canonicalToResponsesBody`,
//! `responsesRespToCanonical`, `canonicalToResponsesResp` in `../convert.js`.
//!
//! Responses is a *client* dialect as well as a possible *upstream* dialect (a channel with
//! `useResponses: true`), so both directions are implemented here.

use serde_json::{Map, Value};

use super::{default_finish, merge_extra, pick_params, with_extra};
use crate::ir::{Dialect, Message, Request, Response, Role, ToolCall, Usage};
use crate::util::{js_string, norm_stop, rand_id, to_text, truthy, Obj};

const CONSUMED: &[&str] = &[
    "model",
    "stream",
    "input",
    "instructions",
    "temperature",
    "top_p",
    "max_tokens",
    "max_output_tokens",
    "stop",
    "tools",
    "tool_choice",
    "reasoning",
    "text",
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

/// `responsesContentToContent`: `input_text`/`output_text`/`text` collapse to a string when alone.
pub fn content_to_content(content: &Value) -> Value {
    match content {
        Value::String(s) => Value::String(s.clone()),
        Value::Array(items) => {
            let mut out: Vec<Value> = Vec::new();
            for p in items {
                match p.get("type").and_then(Value::as_str).unwrap_or("") {
                    "input_text" | "output_text" | "text" => {
                        if let Some(t) = p.get("text").and_then(Value::as_str) {
                            out.push(Obj::new().set_str("type", "text").set_str("text", t).build());
                        }
                    }
                    "input_image" => {
                        if let Some(img) = p.get("image_url") {
                            let mut wrapper = Obj::new();
                            if let Some(url) = img.as_str() {
                                wrapper.set_str("url", url);
                            } else {
                                for (k, v) in img.as_object().into_iter().flatten() {
                                    wrapper.set(k, v.clone());
                                }
                            }
                            out.push(
                                Obj::new().set_str("type", "image_url").set("image_url", wrapper.build()).build(),
                            );
                        }
                    }
                    "input_file" => {
                        if let Some(u) = p.get("file_url").and_then(Value::as_str) {
                            if !u.is_empty() {
                                out.push(
                                    Obj::new()
                                        .set_str("type", "image_url")
                                        .set("image_url", Obj::new().set_str("url", u).build())
                                        .build(),
                                );
                            }
                        }
                    }
                    _ => {}
                }
            }
            if out.is_empty() {
                return Value::String(String::new());
            }
            if out.len() == 1 && out[0].get("type").and_then(Value::as_str) == Some("text") {
                return out.remove(0).get("text").cloned().unwrap_or(Value::String(String::new()));
            }
            Value::Array(out)
        }
        _ => Value::String(String::new()),
    }
}

pub fn parse(body: &Value, url_model: Option<&str>) -> Request {
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or(url_model)
        .unwrap_or("")
        .to_string();
    let mut req = Request::new(model, Dialect::Responses);
    req.stream = body.get("stream").map(truthy).unwrap_or(false);

    match body.get("instructions") {
        Some(Value::String(s)) if !s.is_empty() => req.messages.push(Message::text(Role::System, s)),
        Some(Value::Array(items)) => {
            let text: String = items
                .iter()
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect();
            if !text.is_empty() {
                req.messages.push(Message::text(Role::System, text));
            }
        }
        _ => {}
    }

    let raw_input: Vec<Value> = match body.get("input") {
        Some(Value::String(s)) => vec![Value::String(s.clone())],
        Some(Value::Array(items)) => items.clone(),
        _ => Vec::new(),
    };

    for item in raw_input {
        if let Value::String(s) = item {
            req.messages.push(Message::text(Role::User, s));
            continue;
        }
        let Some(obj) = item.as_object() else { continue };
        match obj.get("type").and_then(Value::as_str).unwrap_or("") {
            "function_call" => {
                let id = obj
                    .get("call_id")
                    .or_else(|| obj.get("id"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| rand_id("call_"));
                let name = obj.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                let arguments = match obj.get("arguments") {
                    Some(Value::String(s)) => s.clone(),
                    Some(other) => other.to_string(),
                    None => "{}".to_string(),
                };
                req.messages.push(
                    Message::text(Role::Assistant, "")
                        .with_tool_calls(vec![ToolCall::new(Some(id), name, arguments)]),
                );
            }
            "function_call_output" => {
                let id = obj.get("call_id").and_then(Value::as_str).unwrap_or("").to_string();
                let content = match obj.get("output") {
                    Some(Value::String(s)) => Value::String(s.clone()),
                    Some(other) => Value::String(other.to_string()),
                    None => Value::String("{}".to_string()),
                };
                req.messages.push(Message::new(Role::Tool, content).with_tool_call_id(Some(id)));
            }
            _ => {
                let raw_role = obj.get("role").and_then(Value::as_str).unwrap_or("user");
                let role = if raw_role == "developer" { "system" } else { raw_role };
                let content = content_to_content(obj.get("content").unwrap_or(&Value::Null));
                if role == "system" {
                    if let Some(first) = req.messages.first_mut() {
                        if first.role == Role::System {
                            let merged = format!("{}\n{}", to_text(&first.content), to_text(&content));
                            first.content = Value::String(merged);
                            continue;
                        }
                    }
                }
                req.messages.push(Message::new(Role::parse(role).unwrap_or(Role::User), content));
            }
        }
    }

    if let Some(tools) = body.get("tools").and_then(Value::as_array) {
        if !tools.is_empty() {
            let mapped = tools
                .iter()
                .map(|t| {
                    if t.get("type").and_then(Value::as_str) != Some("function") {
                        return t.clone();
                    }
                    let params = t
                        .get("parameters")
                        .filter(|v| v.is_object())
                        .cloned()
                        .unwrap_or_else(|| Obj::new().set_str("type", "object").build());
                    let mut function = Obj::new();
                    function.set("name", t.get("name").cloned().unwrap_or(Value::Null));
                    function.set_str("description", t.get("description").and_then(Value::as_str).unwrap_or(""));
                    function.set("parameters", params);
                    let mut o = Obj::new();
                    o.set_str("type", "function");
                    o.set("function", function.build());
                    o.build()
                })
                .collect();
            req.tools = Some(Value::Array(mapped));
        }
    }

    match body.get("tool_choice") {
        Some(Value::String(s)) => req.tool_choice = Some(Value::String(s.clone())),
        Some(tc) if tc.get("type").and_then(Value::as_str) == Some("function") => {
            if let Some(name) = tc.get("name").and_then(Value::as_str) {
                let mut function = Obj::new();
                function.set_str("name", name);
                let mut o = Obj::new();
                o.set_str("type", "function");
                o.set("function", function.build());
                req.tool_choice = Some(o.build());
            }
        }
        _ => {}
    }

    req.temperature = body.get("temperature").cloned();
    req.top_p = body.get("top_p").cloned();
    req.max_tokens = body.get("max_output_tokens").or_else(|| body.get("max_tokens")).cloned();
    req.stop = norm_stop(body.get("stop"));

    pick_params(body, &mut req);
    if req.param("reasoning_effort").is_none() {
        if let Some(effort) = body.get("reasoning").and_then(|r| r.get("effort")).filter(|v| !v.is_null()) {
            req.set_param("reasoning_effort", effort.clone());
        }
    }
    if let Some(format) = body.get("text").and_then(|t| t.get("format")) {
        if let Some(rf) = text_format_to_openai(format) {
            req.set_param("response_format", rf);
        }
    }

    with_extra(req, body, CONSUMED, Dialect::Responses)
}

/// `text.format` (Responses) → `response_format` (Chat Completions).
pub fn text_format_to_openai(f: &Value) -> Option<Value> {
    match f.get("type").and_then(Value::as_str)? {
        "json_schema" => {
            let mut js = Obj::new();
            js.set_str("name", f.get("name").and_then(Value::as_str).unwrap_or("output"));
            js.set("schema", f.get("schema").cloned().unwrap_or(Value::Null));
            if let Some(strict) = f.get("strict") {
                js.set_bool("strict", truthy(strict));
            }
            let mut out = Obj::new();
            out.set_str("type", "json_schema");
            out.set("json_schema", js.build());
            Some(out.build())
        }
        "json_object" => Some(Obj::new().set_str("type", "json_object").build()),
        _ => None,
    }
}

/// `response_format` → Responses `text.format` / Claude `output_config.format`.
pub fn openai_text_format(rf: &Value) -> Option<Value> {
    match rf.get("type").and_then(Value::as_str)? {
        "json_schema" => {
            let js = rf.get("json_schema").cloned().unwrap_or(Value::Null);
            let mut out = Obj::new();
            out.set_str("type", "json_schema");
            out.set_str("name", js.get("name").and_then(Value::as_str).unwrap_or("output"));
            out.set(
                "schema",
                js.get("schema")
                    .or_else(|| rf.get("schema"))
                    .cloned()
                    .unwrap_or_else(|| Obj::new().set_str("type", "object").build()),
            );
            if let Some(strict) = js.get("strict") {
                out.set_bool("strict", truthy(strict));
            }
            Some(out.build())
        }
        "json_object" => Some(Obj::new().set_str("type", "json_object").build()),
        _ => None,
    }
}

pub fn build(req: &Request) -> Value {
    let mut instructions: Vec<String> = Vec::new();
    let mut input: Vec<Value> = Vec::new();

    for m in &req.messages {
        match m.role {
            Role::System => {
                let t = to_text(&m.content);
                if !t.is_empty() {
                    instructions.push(t);
                }
            }
            Role::Assistant => {
                let mut parts: Vec<Value> = Vec::new();
                match &m.content {
                    Value::String(s) => {
                        if !s.is_empty() {
                            parts.push(Obj::new().set_str("type", "output_text").set_str("text", s).build());
                        }
                    }
                    Value::Array(items) => {
                        for p in items {
                            match p.get("type").and_then(Value::as_str).unwrap_or("") {
                                "text" => {
                                    if let Some(t) = p.get("text").and_then(Value::as_str) {
                                        parts.push(Obj::new().set_str("type", "output_text").set_str("text", t).build());
                                    }
                                }
                                "image_url" => {
                                    if let Some(url) = p.get("image_url").and_then(|i| i.get("url")).and_then(Value::as_str) {
                                        input.push(
                                            Obj::new().set_str("type", "input_image").set_str("image_url", url).build(),
                                        );
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
                for tc in &m.tool_calls {
                    let mut item = Obj::new();
                    item.set_str("type", "function_call");
                    item.set_str("call_id", tc.id.clone().unwrap_or_else(|| rand_id("call_")).as_str());
                    item.set_str("name", &tc.name);
                    item.set_str("arguments", &tc.arguments);
                    input.push(item.build());
                }
                if !parts.is_empty() {
                    let mut msg = Obj::new();
                    msg.set_str("type", "message");
                    msg.set_str("role", "assistant");
                    msg.set("content", Value::Array(parts));
                    input.push(msg.build());
                }
            }
            Role::Tool => {
                let mut item = Obj::new();
                item.set_str("type", "function_call_output");
                item.set_str("call_id", m.tool_call_id.as_deref().unwrap_or(""));
                item.set_str("output", &to_text(&m.content));
                input.push(item.build());
            }
            Role::User => {
                let content = match &m.content {
                    Value::String(s) => Value::String(if s.is_empty() { " ".to_string() } else { s.clone() }),
                    Value::Array(items) => {
                        let mapped: Vec<Value> = items
                            .iter()
                            .filter_map(|p| match p.get("type").and_then(Value::as_str) {
                                Some("text") => p
                                    .get("text")
                                    .and_then(Value::as_str)
                                    .map(|t| Obj::new().set_str("type", "input_text").set_str("text", t).build()),
                                Some("image_url") => p
                                    .get("image_url")
                                    .and_then(|i| i.get("url"))
                                    .and_then(Value::as_str)
                                    .map(|u| Obj::new().set_str("type", "input_image").set_str("image_url", u).build()),
                                _ => None,
                            })
                            .collect();
                        if mapped.is_empty() {
                            Value::String(" ".to_string())
                        } else {
                            Value::Array(mapped)
                        }
                    }
                    _ => Value::String(" ".to_string()),
                };
                let mut msg = Obj::new();
                msg.set_str("type", "message");
                msg.set_str("role", "user");
                msg.set("content", content);
                input.push(msg.build());
            }
        }
    }

    if input.is_empty() {
        input.push(Value::String(" ".to_string()));
    }

    let mut body = Obj::new();
    body.set_str("model", &req.model);
    body.set("input", Value::Array(input));
    body.set_bool("stream", req.stream);
    if !instructions.is_empty() {
        body.set_str("instructions", &instructions.join("\n"));
    }
    body.set_opt("temperature", req.temperature.clone());
    body.set_opt("top_p", req.top_p.clone());
    if let Some(max) = &req.max_tokens {
        body.set("max_output_tokens", max.clone());
    }
    if let Some(stop) = &req.stop {
        if !stop.is_empty() {
            body.set("stop", Value::Array(stop.iter().cloned().map(Value::String).collect()));
        }
    }

    if let Some(tools) = req.tools.as_ref().and_then(Value::as_array) {
        if !tools.is_empty() {
            let mapped = tools
                .iter()
                .map(|t| {
                    if t.get("type").and_then(Value::as_str) != Some("function") {
                        return t.clone();
                    }
                    let function = t.get("function").cloned().unwrap_or(Value::Null);
                    let mut o = Obj::new();
                    o.set_str("type", "function");
                    o.set("name", function.get("name").cloned().unwrap_or(Value::Null));
                    o.set_str("description", function.get("description").and_then(Value::as_str).unwrap_or(""));
                    o.set(
                        "parameters",
                        function
                            .get("parameters")
                            .filter(|v| v.is_object())
                            .cloned()
                            .unwrap_or_else(|| Obj::new().set_str("type", "object").build()),
                    );
                    o.build()
                })
                .collect::<Vec<_>>();
            body.set("tools", Value::Array(mapped));
            if let Some(choice) = &req.tool_choice {
                let mapped_choice = match choice {
                    Value::String(s) if s == "required" || s == "none" || s == "auto" => Some(choice.clone()),
                    Value::Object(m) => m
                        .get("function")
                        .and_then(|f| f.get("name"))
                        .and_then(Value::as_str)
                        .map(|name| {
                            Obj::new().set_str("type", "function").set_str("name", name).build()
                        }),
                    _ => None,
                };
                body.set("tool_choice", mapped_choice.unwrap_or_else(|| Value::String("auto".to_string())));
            }
        }
    }

    if let Some(effort) = req.param("reasoning_effort") {
        let mut r = Obj::new();
        r.set("effort", effort.clone());
        body.set("reasoning", r.build());
    }
    if let Some(rf) = req.param("response_format") {
        if let Some(format) = openai_text_format(rf) {
            let mut text = Obj::new();
            text.set("format", format);
            body.set("text", text.build());
        }
    }
    for key in ["parallel_tool_calls", "metadata", "user", "store", "service_tier"] {
        if let Some(v) = req.param(key) {
            body.set(key, v.clone());
        }
    }

    let mut built = body.build();
    merge_extra(&mut built, req, Dialect::Responses);
    built
}

pub fn parse_response(j: &Value) -> Response {
    let mut text = String::new();
    let mut reasoning: Vec<String> = Vec::new();
    let mut tool_calls: Vec<ToolCall> = Vec::new();

    if let Some(output) = j.get("output").and_then(Value::as_array) {
        for item in output {
            match item.get("type").and_then(Value::as_str).unwrap_or("") {
                "message" => {
                    if let Some(content) = item.get("content").and_then(Value::as_array) {
                        for p in content {
                            if p.get("type").and_then(Value::as_str) == Some("output_text") {
                                text.push_str(p.get("text").and_then(Value::as_str).unwrap_or(""));
                            }
                        }
                    }
                }
                "function_call" => {
                    let id = item
                        .get("id")
                        .or_else(|| item.get("call_id"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| rand_id("call_"));
                    let name = item.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                    let arguments = match item.get("arguments") {
                        Some(Value::String(s)) => s.clone(),
                        Some(other) => other.to_string(),
                        None => "{}".to_string(),
                    };
                    tool_calls.push(ToolCall::new(Some(id), name, arguments));
                }
                "reasoning" => {
                    let sums: Vec<&str> = item
                        .get("summary")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter(|s| s.get("type").and_then(Value::as_str) == Some("summary_text"))
                                .filter_map(|s| s.get("text").and_then(Value::as_str))
                                .collect()
                        })
                        .unwrap_or_default();
                    if !sums.is_empty() {
                        reasoning.push(sums.join("\n"));
                    }
                }
                _ => {}
            }
        }
    }

    let usage = j.get("usage").cloned().unwrap_or(Value::Null);
    let cached = usage
        .get("input_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let status = j.get("status").and_then(Value::as_str).unwrap_or("completed");
    let mut finish = match status {
        "incomplete" => crate::ir::FinishReason::Length,
        "failed" => crate::ir::FinishReason::ContentFilter,
        _ => crate::ir::FinishReason::Stop,
    };
    if !tool_calls.is_empty() {
        finish = crate::ir::FinishReason::ToolCalls;
    }

    Response {
        text,
        reasoning: if reasoning.is_empty() { None } else { Some(reasoning.join("\n")) },
        tool_calls,
        finish,
        usage: Usage {
            input: usage.get("input_tokens").and_then(Value::as_u64).unwrap_or(0),
            output: usage.get("output_tokens").and_then(Value::as_u64).unwrap_or(0),
            cached,
            cache_read: Some(cached),
            cache_write: None,
            reasoning: usage
                .get("output_tokens_details")
                .and_then(|d| d.get("reasoning_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0),
        },
    }
}

pub fn responses_usage(u: &Usage) -> Value {
    let mut out = Obj::new();
    let input = u.input as i64;
    let output = u.output as i64;
    out.set_num("input_tokens", input);
    out.set_num("output_tokens", output);
    out.set_num("total_tokens", input + output);
    let cached = u.effective_cached();
    if cached > 0 {
        let mut d = Obj::new();
        d.set_num("cached_tokens", cached as i64);
        out.set("input_tokens_details", d.build());
    }
    if u.reasoning > 0 {
        let mut d = Obj::new();
        d.set_num("reasoning_tokens", u.reasoning as i64);
        out.set("output_tokens_details", d.build());
    }
    out.build()
}

pub fn build_response(resp: &Response, model: &str) -> Value {
    let mut output: Vec<Value> = Vec::new();
    if let Some(reasoning) = &resp.reasoning {
        let mut summary = Obj::new();
        summary.set_str("type", "summary_text");
        summary.set_str("text", reasoning);
        let mut item = Obj::new();
        item.set_str("type", "reasoning");
        item.set_str("id", &rand_id("rs_"));
        item.set("summary", Value::Array(vec![summary.build()]));
        output.push(item.build());
    }
    for tc in &resp.tool_calls {
        let mut item = Obj::new();
        item.set_str("type", "function_call");
        item.set_str("id", &rand_id("fc_"));
        item.set_str("call_id", tc.id.clone().unwrap_or_else(|| rand_id("call_")).as_str());
        item.set_str("name", &tc.name);
        item.set_str("arguments", &tc.arguments);
        item.set_str("status", "completed");
        output.push(item.build());
    }
    let content = if resp.text.is_empty() {
        Vec::new()
    } else {
        let mut part = Obj::new();
        part.set_str("type", "output_text");
        part.set_str("text", &resp.text);
        part.set("annotations", Value::Array(Vec::new()));
        vec![part.build()]
    };
    let mut message = Obj::new();
    message.set_str("type", "message");
    message.set_str("id", &rand_id("msg_"));
    message.set_str("status", "completed");
    message.set_str("role", "assistant");
    message.set("content", Value::Array(content));
    output.push(message.build());

    let fin_status = match resp.finish {
        crate::ir::FinishReason::Length | crate::ir::FinishReason::ContentFilter => "incomplete",
        _ => "completed",
    };
    let mut out = Obj::new();
    out.set_str("id", &rand_id("resp_"));
    out.set_str("object", "response");
    out.set_num("created_at", crate::util::now_sec() as i64);
    out.set_str("status", fin_status);
    out.set_str("model", model);
    out.set("output", Value::Array(output));
    out.set(
        "incomplete_details",
        if resp.finish == crate::ir::FinishReason::Length {
            Obj::new().set_str("reason", "max_output_tokens").build()
        } else {
            Value::Null
        },
    );
    out.set("instructions", Value::Null);
    out.set("metadata", Value::Object(Map::new()));
    out.set_bool("parallel_tool_calls", true);
    out.set("usage", responses_usage(&resp.usage));
    out.set("error", Value::Null);
    out.build()
}
