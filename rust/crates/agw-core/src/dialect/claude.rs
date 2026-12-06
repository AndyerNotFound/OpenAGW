//! Claude Messages dialect — `claudeToCanonical`, `canonicalToClaudeBody`,
//! `claudeRespToCanonical`, `canonicalToClaudeResp` in `../convert.js`.

use serde_json::{Map, Value};

use super::{default_finish, merge_extra, pick_params, with_extra};
use crate::ir::{number, Dialect, FinishReason, Message, Request, Response, Role, ToolCall, Usage};
use crate::util::{js_string, norm_stop, rand_id, to_text, truthy, Obj};

const CONSUMED: &[&str] = &[
    "model",
    "stream",
    "messages",
    "system",
    "temperature",
    "top_p",
    "max_tokens",
    "stop_sequences",
    "tools",
    "tool_choice",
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
    let mut req = Request::new(model, Dialect::Claude);
    req.stream = body.get("stream").map(truthy).unwrap_or(false);

    if let Some(system) = body.get("system") {
        let s = match system {
            Value::String(s) => s.clone(),
            Value::Array(blocks) => blocks
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                .map(|b| b.get("text").and_then(Value::as_str).unwrap_or(""))
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        };
        if !s.is_empty() {
            req.messages.push(Message::text(Role::System, s));
        }
    }

    if let Some(list) = body.get("messages").and_then(Value::as_array) {
        for m in list {
            let Some(obj) = m.as_object() else { continue };
            let role = obj.get("role").and_then(Value::as_str).unwrap_or("user");

            let blocks: Vec<Value> = match obj.get("content") {
                Some(Value::Array(items)) => items.clone(),
                Some(Value::Null) | None => Vec::new(),
                Some(other) => vec![Obj::new().set_str("type", "text").set_str("text", &js_string(other)).build()],
            };

            let mut parts: Vec<Value> = Vec::new();
            let mut tool_calls: Vec<ToolCall> = Vec::new();
            for b in &blocks {
                match b.get("type").and_then(Value::as_str).unwrap_or("") {
                    "text" => {
                        let text = b.get("text").and_then(Value::as_str).unwrap_or("");
                        parts.push(Obj::new().set_str("type", "text").set_str("text", text).build());
                    }
                    "image" => {
                        let Some(source) = b.get("source") else { continue };
                        match source.get("type").and_then(Value::as_str).unwrap_or("") {
                            "base64" => {
                                let media =
                                    source.get("media_type").and_then(Value::as_str).unwrap_or("image/png");
                                let data = source.get("data").and_then(Value::as_str).unwrap_or("");
                                parts.push(image_part(&format!("data:{media};base64,{data}")));
                            }
                            "url" => {
                                if let Some(url) = source.get("url").and_then(Value::as_str) {
                                    parts.push(image_part(url));
                                }
                            }
                            _ => {}
                        }
                    }
                    "tool_use" => {
                        let id = b
                            .get("id")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                            .unwrap_or_else(|| rand_id("call_"));
                        let name = b.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                        let input = b.get("input").cloned().unwrap_or(Value::Object(Map::new()));
                        tool_calls.push(ToolCall::new(Some(id), name, input.to_string()));
                    }
                    "tool_result" => {
                        let content = match b.get("content") {
                            Some(Value::String(s)) => s.clone(),
                            Some(Value::Array(items)) => items
                                .iter()
                                .filter(|x| x.get("type").and_then(Value::as_str) == Some("text"))
                                .map(|x| x.get("text").and_then(Value::as_str).unwrap_or(""))
                                .collect::<Vec<_>>()
                                .join("\n"),
                            _ => String::new(),
                        };
                        let id = b.get("tool_use_id").and_then(Value::as_str).unwrap_or("").to_string();
                        req.messages.push(Message::text(Role::Tool, content).with_tool_call_id(Some(id)));
                    }
                    // thinking / document / server_tool_use are dropped, as in the Node code.
                    _ => {}
                }
            }

            if role == "assistant" {
                if !parts.is_empty() || !tool_calls.is_empty() {
                    let content = if parts.is_empty() { Value::String(String::new()) } else { Value::Array(parts) };
                    req.messages.push(
                        Message::new(Role::Assistant, content).with_tool_calls(tool_calls),
                    );
                }
            } else if !parts.is_empty() {
                req.messages.push(Message::new(Role::User, Value::Array(parts)));
            }
        }
    }

    req.temperature = body.get("temperature").cloned();
    req.top_p = body.get("top_p").cloned();
    req.max_tokens = body.get("max_tokens").cloned();
    req.stop = norm_stop(body.get("stop_sequences"));
    req.tools = claude_tools_to_openai(body.get("tools"));
    req.tool_choice = claude_choice_to_openai(body.get("tool_choice"));

    pick_params(body, &mut req);

    if req.param_str("user").is_none() {
        if let Some(user_id) = body.get("metadata").and_then(|m| m.get("user_id")) {
            req.set_param("user", Value::String(js_string(user_id)));
        }
    }

    with_extra(req, body, CONSUMED, Dialect::Claude)
}

fn image_part(url: &str) -> Value {
    let mut img = Obj::new();
    img.set_str("url", url);
    let mut part = Obj::new();
    part.set_str("type", "image_url");
    part.set("image_url", img.build());
    part.build()
}

pub fn claude_tools_to_openai(tools: Option<&Value>) -> Option<Value> {
    let items = tools?.as_array()?;
    if items.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(items.len());
    for t in items {
        let schema = t
            .get("input_schema")
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| Obj::new().set_str("type", "object").build());
        let mut function = Obj::new();
        function.set_str("name", t.get("name").and_then(Value::as_str).unwrap_or(""));
        function.set_str("description", t.get("description").and_then(Value::as_str).unwrap_or(""));
        function.set("parameters", schema);
        let mut f = Obj::new();
        f.set_str("type", "function");
        f.set("function", function.build());
        out.push(f.build());
    }
    Some(Value::Array(out))
}

pub fn claude_choice_to_openai(choice: Option<&Value>) -> Option<Value> {
    let tc = choice?;
    match tc.get("type").and_then(Value::as_str)? {
        "auto" => Some(Value::String("auto".to_string())),
        "any" => Some(Value::String("required".to_string())),
        "tool" => {
            let name = tc.get("name").and_then(Value::as_str)?;
            let mut function = Obj::new();
            function.set_str("name", name);
            let mut out = Obj::new();
            out.set_str("type", "function");
            out.set("function", function.build());
            Some(out.build())
        }
        _ => None,
    }
}

pub fn build(req: &Request) -> Value {
    let mut turns: Vec<(String, Vec<Value>)> = Vec::new();
    let mut push_turn = |role: &str, blocks: Vec<Value>, turns: &mut Vec<(String, Vec<Value>)>| {
        if blocks.is_empty() {
            return;
        }
        if let Some(last) = turns.last_mut() {
            if last.0 == role {
                last.1.extend(blocks);
                return;
            }
        }
        turns.push((role.to_string(), blocks));
    };

    for m in &req.messages {
        match m.role {
            Role::System => continue,
            Role::Tool => push_turn(
                "user",
                vec![tool_result_block(m.tool_call_id.as_deref().unwrap_or(""), &to_text(&m.content))],
                &mut turns,
            ),
            Role::Assistant => {
                let mut blocks = blocks_to_claude(&m.content);
                for tc in &m.tool_calls {
                    let input = tc.arguments_as_object();
                    let mut b = Obj::new();
                    b.set_str("type", "tool_use");
                    b.set_str("id", tc.id.clone().unwrap_or_else(|| rand_id("toolu_")).as_str());
                    b.set_str("name", &tc.name);
                    b.set("input", input);
                    blocks.push(b.build());
                }
                if blocks.is_empty() {
                    blocks.push(Obj::new().set_str("type", "text").set_str("text", "").build());
                }
                push_turn("assistant", blocks, &mut turns);
            }
            Role::User => push_turn("user", blocks_to_claude(&m.content), &mut turns),
        }
    }
    if turns.is_empty() {
        turns.push((
            "user".to_string(),
            vec![Obj::new().set_str("type", "text").set_str("text", " ").build()],
        ));
    }

    let sys_parts: Vec<String> = req
        .messages
        .iter()
        .filter(|m| m.role == Role::System)
        .map(|m| to_text(&m.content))
        .filter(|s| !s.is_empty())
        .collect();

    let mut body = Obj::new();
    body.set_str("model", &req.model);
    let messages = turns
        .iter()
        .map(|(role, blocks)| {
            Obj::new().set_str("role", role).set("content", Value::Array(blocks.clone())).build()
        })
        .collect::<Vec<_>>();
    body.set("messages", Value::Array(messages));

    let mut max_tokens = match &req.max_tokens {
        Some(v) => number(v.as_f64().unwrap_or(0.0)),
        None => Value::from(4096),
    };
    let mut think: Option<Value> = None;
    if let Some(t) = req.param("thinking").filter(|v| v.is_object()) {
        think = Some(t.clone());
    } else if let Some(tc) = req.param("thinking_config").filter(|v| v.is_object()) {
        let budget = tc
            .get("thinkingBudget")
            .or_else(|| tc.get("thinking_budget"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        if budget > 0.0 {
            let mut t = Obj::new();
            t.set_str("type", "enabled");
            t.set("budget_tokens", number(budget));
            think = Some(t.build());
        }
    }
    if let Some(t) = &think {
        let budget = t.get("budget_tokens").and_then(Value::as_f64).unwrap_or(0.0);
        if t.get("type").and_then(Value::as_str) == Some("enabled") && budget > 0.0 {
            let current = max_tokens.as_f64().unwrap_or(0.0);
            if current <= budget {
                max_tokens = number(budget + 1024.0);
            }
        }
        body.set("thinking", t.clone());
    }
    body.set("max_tokens", max_tokens);
    body.set_bool("stream", req.stream);

    if !sys_parts.is_empty() {
        body.set_str("system", &sys_parts.join("\n"));
    }
    body.set_opt("temperature", req.temperature.clone());
    body.set_opt("top_p", req.top_p.clone());
    if let Some(stop) = &req.stop {
        if !stop.is_empty() {
            body.set("stop_sequences", Value::Array(stop.iter().cloned().map(Value::String).collect()));
        }
    }
    if let Some(tools) = &req.tools {
        if tools.as_array().map(|a| !a.is_empty()).unwrap_or(false) {
            body.set("tools", claude_tools_from_openai(tools));
            match &req.tool_choice {
                Some(Value::String(s)) if s == "auto" => {
                    body.set("tool_choice", Obj::new().set_str("type", "auto").build());
                }
                Some(Value::String(s)) if s == "required" => {
                    body.set("tool_choice", Obj::new().set_str("type", "any").build());
                }
                Some(Value::String(s)) if s == "none" => {
                    // Claude has no `none`; the tools stay and default to auto.
                }
                Some(Value::Object(m)) => {
                    if let Some(name) = m.get("function").and_then(|f| f.get("name")).and_then(Value::as_str) {
                        body.set(
                            "tool_choice",
                            Obj::new().set_str("type", "tool").set_str("name", name).build(),
                        );
                    }
                }
                _ => {}
            }
        }
    }

    if let Some(top_k) = req.param("top_k") {
        body.set("top_k", top_k.clone());
    }

    let meta = req
        .param("metadata")
        .filter(|m| m.get("user_id").map(|v| !v.is_null()).unwrap_or(false))
        .cloned()
        .or_else(|| req.param("user").cloned().map(|u| {
            Obj::new().set_str("user_id", &js_string(&u)).build()
        }));
    if let Some(meta) = meta {
        let user_id = meta.get("user_id").map(js_string).unwrap_or_default();
        body.set("metadata", Obj::new().set_str("user_id", &user_id).build());
    }
    if let Some(tier) = req.param("service_tier") {
        body.set("service_tier", tier.clone());
    }

    let mut output_config = Map::new();
    if let Some(rf) = req.param("response_format") {
        if let Some(format) = crate::dialect::responses::openai_text_format(rf) {
            if format.get("type").and_then(Value::as_str) == Some("json_schema") {
                let schema = format.get("schema").cloned().unwrap_or(Value::Null);
                let mut f = Obj::new();
                f.set_str("type", "json_schema");
                f.set("schema", schema);
                output_config.insert("format".to_string(), f.build());
            }
        }
    }
    if let Some(effort) = req.param("reasoning_effort").and_then(Value::as_str) {
        if let Some(eff) = claude_effort(effort) {
            output_config.insert("effort".to_string(), Value::String(eff.to_string()));
        }
    }
    if !output_config.is_empty() {
        body.set("output_config", Value::Object(output_config));
    }

    let mut built = body.build();
    merge_extra(&mut built, req, Dialect::Claude);
    built
}

fn tool_result_block(id: &str, content: &str) -> Value {
    let mut b = Obj::new();
    b.set_str("type", "tool_result");
    b.set_str("tool_use_id", id);
    b.set_str("content", content);
    b.build()
}

fn claude_tools_from_openai(tools: &Value) -> Value {
    let items = tools.as_array().cloned().unwrap_or_default();
    let out = items
        .iter()
        .map(|t| {
            let function = t.get("function").cloned().unwrap_or(Value::Null);
            let schema = function
                .get("parameters")
                .filter(|v| v.is_object())
                .cloned()
                .unwrap_or_else(|| Obj::new().set_str("type", "object").build());
            let mut o = Obj::new();
            o.set_str("name", function.get("name").and_then(Value::as_str).unwrap_or(""));
            o.set_str("description", function.get("description").and_then(Value::as_str).unwrap_or(""));
            o.set("input_schema", schema);
            o.build()
        })
        .collect::<Vec<_>>();
    Value::Array(out)
}

fn claude_effort(effort: &str) -> Option<&'static str> {
    match effort.to_ascii_lowercase().as_str() {
        "minimal" | "low" => Some("low"),
        "medium" => Some("medium"),
        "high" => Some("high"),
        "xhigh" => Some("xhigh"),
        _ => None,
    }
}

pub fn blocks_to_claude(content: &Value) -> Vec<Value> {
    match content {
        Value::String(s) => {
            if s.is_empty() {
                Vec::new()
            } else {
                vec![Obj::new().set_str("type", "text").set_str("text", s).build()]
            }
        }
        Value::Array(parts) => {
            let mut out = Vec::new();
            for p in parts {
                match p.get("type").and_then(Value::as_str).unwrap_or("") {
                    "text" => {
                        if let Some(text) = p.get("text").and_then(Value::as_str) {
                            out.push(Obj::new().set_str("type", "text").set_str("text", text).build());
                        }
                    }
                    "image_url" => {
                        let Some(url) = p.get("image_url").and_then(|i| i.get("url")).and_then(Value::as_str) else {
                            continue;
                        };
                        let mut source = Obj::new();
                        if let Some((media, data)) = split_data_url(url) {
                            source.set_str("type", "base64");
                            source.set_str("media_type", media);
                            source.set_str("data", data);
                        } else {
                            source.set_str("type", "url");
                            source.set_str("url", url);
                        }
                        out.push(
                            Obj::new().set_str("type", "image").set("source", source.build()).build(),
                        );
                    }
                    _ => {}
                }
            }
            out
        }
        _ => Vec::new(),
    }
}

/// `^data:([^;,]+);base64,([\s\S]*)$`
pub fn split_data_url(url: &str) -> Option<(&str, &str)> {
    let rest = url.strip_prefix("data:")?;
    let (media, data) = rest.split_once(";base64,")?;
    if media.is_empty() || media.contains(',') || media.contains(';') {
        return None;
    }
    Some((media, data))
}

pub fn parse_response(j: &Value) -> Response {
    let mut text = String::new();
    let mut reasoning: Vec<String> = Vec::new();
    let mut tool_calls: Vec<ToolCall> = Vec::new();
    if let Some(blocks) = j.get("content").and_then(Value::as_array) {
        for b in blocks {
            match b.get("type").and_then(Value::as_str).unwrap_or("") {
                "text" => text.push_str(b.get("text").and_then(Value::as_str).unwrap_or("")),
                "thinking" => reasoning.push(b.get("thinking").and_then(Value::as_str).unwrap_or("").to_string()),
                "tool_use" => {
                    let id = b.get("id").and_then(Value::as_str).map(str::to_string);
                    let name = b.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                    let input = b.get("input").cloned().unwrap_or(Value::Object(Map::new()));
                    tool_calls.push(ToolCall::new(id, name, input.to_string()));
                }
                _ => {}
            }
        }
    }
    let usage = j.get("usage").cloned().unwrap_or(Value::Null);
    let read = usage.get("cache_read_input_tokens").and_then(Value::as_u64).unwrap_or(0);
    let write = usage.get("cache_creation_input_tokens").and_then(Value::as_u64).unwrap_or(0);

    Response {
        text,
        reasoning: if reasoning.is_empty() { None } else { Some(reasoning.join("\n")) },
        tool_calls,
        finish: default_finish(
            j.get("stop_reason").and_then(Value::as_str).and_then(FinishReason::from_claude),
        ),
        usage: Usage {
            input: usage.get("input_tokens").and_then(Value::as_u64).unwrap_or(0),
            output: usage.get("output_tokens").and_then(Value::as_u64).unwrap_or(0),
            cached: read + write,
            cache_read: Some(read),
            cache_write: Some(write),
            reasoning: 0,
        },
    }
}

pub fn claude_usage(u: &Usage) -> Value {
    let mut out = Obj::new();
    out.set_num("input_tokens", u.input as i64);
    out.set_num("output_tokens", u.output as i64);
    let read = u.effective_cached();
    let write = u.cache_write.unwrap_or(0);
    if read > 0 {
        out.set_num("cache_read_input_tokens", read as i64);
    }
    if write > 0 {
        out.set_num("cache_creation_input_tokens", write as i64);
    }
    out.build()
}

pub fn build_response(resp: &Response, model: &str) -> Value {
    let mut content = Vec::new();
    if let Some(reasoning) = &resp.reasoning {
        content.push(Obj::new().set_str("type", "thinking").set_str("thinking", reasoning).build());
    }
    if !resp.text.is_empty() {
        content.push(Obj::new().set_str("type", "text").set_str("text", &resp.text).build());
    }
    for tc in &resp.tool_calls {
        let input = tc.arguments_as_object();
        let mut b = Obj::new();
        b.set_str("type", "tool_use");
        b.set_str("id", tc.id.clone().unwrap_or_else(|| rand_id("toolu_")).as_str());
        b.set_str("name", &tc.name);
        b.set("input", input);
        content.push(b.build());
    }
    if content.is_empty() {
        content.push(Obj::new().set_str("type", "text").set_str("text", "").build());
    }

    let mut out = Obj::new();
    out.set_str("id", &rand_id("msg_"));
    out.set_str("type", "message");
    out.set_str("role", "assistant");
    out.set_str("model", model);
    out.set("content", Value::Array(content));
    out.set_str("stop_reason", resp.finish.to_claude());
    out.set("stop_sequence", Value::Null);
    out.set("usage", claude_usage(&resp.usage));
    out.build()
}
