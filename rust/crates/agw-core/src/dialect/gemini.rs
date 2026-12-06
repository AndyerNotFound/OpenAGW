//! Gemini `generateContent` dialect — `geminiToCanonical`, `canonicalToGeminiBody`,
//! `geminiRespToCanonical`, `canonicalToGeminiResp` in `../convert.js`.
//!
//! Two details that differ from the OpenAI parser on purpose:
//! * `model` comes from the URL first (`/v1beta/models/<model>:generateContent`), then the body;
//! * a tool call's id is synthesised (`call_gm_<name>_<n>`) because Gemini has no ids, and the
//!   later `functionResponse` looks its name up by remembering which name produced which id.

use serde_json::{Map, Value};

use super::{default_finish, merge_extra, pick_params, with_extra};
use crate::ir::{number, Dialect, FinishReason, Message, Request, Response, Role, ToolCall, Usage};
use crate::util::{js_string, norm_stop, rand_id, safe_parse, to_text, truthy, Obj};

const CONSUMED: &[&str] = &[
    "model",
    "stream",
    "contents",
    "systemInstruction",
    "system_instruction",
    "generationConfig",
    "generation_config",
    "tools",
    "toolConfig",
    "tool_config",
    "safetySettings",
    "safety_settings",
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
    "thinking_config",
];

pub fn parse(body: &Value, url_model: Option<&str>) -> Request {
    let model = url_model
        .filter(|s| !s.is_empty())
        .or_else(|| body.get("model").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();

    let mut req = Request::new(model, Dialect::Gemini);
    req.stream = body.get("stream").map(truthy).unwrap_or(false);

    let sys = body.get("systemInstruction").or_else(|| body.get("system_instruction"));
    if let Some(parts) = sys.and_then(|s| s.get("parts")).and_then(Value::as_array) {
        let text: String = parts
            .iter()
            .map(|p| p.get("text").and_then(Value::as_str).unwrap_or(""))
            .collect();
        if !text.is_empty() {
            req.messages.push(Message::text(Role::System, text));
        }
    }

    let mut call_seq: usize = 0;
    let mut last_name: Map<String, Value> = Map::new();

    if let Some(contents) = body.get("contents").and_then(Value::as_array) {
        for c in contents {
            let Some(parts) = c.get("parts").and_then(Value::as_array) else { continue };
            let role = if c.get("role").and_then(Value::as_str) == Some("model") { "assistant" } else { "user" };

            let mut part_values: Vec<Value> = Vec::new();
            let mut tool_calls: Vec<ToolCall> = Vec::new();
            let mut tool_msgs: Vec<Message> = Vec::new();

            for p in parts {
                if let Some(text) = p.get("text").and_then(Value::as_str) {
                    if p.get("thought").map(truthy).unwrap_or(false) {
                        continue;
                    }
                    part_values.push(Obj::new().set_str("type", "text").set_str("text", text).build());
                    continue;
                }
                if let Some(inline) = p.get("inlineData").or_else(|| p.get("inline_data")) {
                    let mime = inline
                        .get("mimeType")
                        .or_else(|| inline.get("mime_type"))
                        .and_then(Value::as_str)
                        .unwrap_or("image/png");
                    let data = inline.get("data").and_then(Value::as_str).unwrap_or("");
                    part_values.push(image_part(&format!("data:{mime};base64,{data}")));
                    continue;
                }
                if let Some(file) = p.get("fileData").or_else(|| p.get("file_data")) {
                    if let Some(uri) = file.get("fileUri").or_else(|| file.get("file_uri")).and_then(Value::as_str) {
                        part_values.push(image_part(uri));
                    }
                    continue;
                }
                if let Some(call) = p.get("functionCall").or_else(|| p.get("function_call")) {
                    let name = call.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                    let id = format!("call_gm_{}_{}", if name.is_empty() { "fn" } else { &name }, call_seq);
                    call_seq += 1;
                    let args = call.get("args").cloned().unwrap_or(Value::Object(Map::new()));
                    tool_calls.push(ToolCall::new(Some(id.clone()), name.clone(), args.to_string()));
                    last_name.insert(name, Value::String(id));
                    continue;
                }
                if let Some(resp) = p.get("functionResponse").or_else(|| p.get("function_response")) {
                    let name = resp.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                    let id = match last_name.get(&name) {
                        Some(Value::String(s)) => s.clone(),
                        _ => format!("call_gm_{name}"),
                    };
                    let content = resp
                        .get("response")
                        .cloned()
                        .unwrap_or(Value::Object(Map::new()))
                        .to_string();
                    tool_msgs.push(
                        Message::text(Role::Tool, content).with_name(Some(name)).with_tool_call_id(Some(id)),
                    );
                }
            }

            if role == "assistant" && (!part_values.is_empty() || !tool_calls.is_empty()) {
                let content =
                    if part_values.is_empty() { Value::String(String::new()) } else { Value::Array(part_values) };
                req.messages.push(Message::new(Role::Assistant, content).with_tool_calls(tool_calls));
            } else if !part_values.is_empty() {
                req.messages.push(Message::new(Role::User, Value::Array(part_values)));
            }
            req.messages.extend(tool_msgs);
        }
    }

    let g = body
        .get("generationConfig")
        .or_else(|| body.get("generation_config"))
        .cloned()
        .unwrap_or(Value::Object(Map::new()));

    req.temperature = g.get("temperature").cloned();
    req.top_p = g.get("topP").or_else(|| g.get("top_p")).cloned();
    req.max_tokens = g.get("maxOutputTokens").or_else(|| g.get("max_output_tokens")).cloned();
    req.stop = norm_stop(g.get("stopSequences").or_else(|| g.get("stop_sequences")));

    if let Some(v) = g.get("topK").or_else(|| g.get("top_k")) {
        req.set_param("top_k", v.clone());
    }
    if let Some(v) = g.get("presencePenalty").or_else(|| g.get("presence_penalty")) {
        req.set_param("presence_penalty", v.clone());
    }
    if let Some(v) = g.get("frequencyPenalty").or_else(|| g.get("frequency_penalty")) {
        req.set_param("frequency_penalty", v.clone());
    }
    if let Some(v) = g.get("seed") {
        req.set_param("seed", v.clone());
    }
    if let Some(v) = g.get("candidateCount").or_else(|| g.get("candidate_count")) {
        req.set_param("n", v.clone());
    }
    if let Some(v) = g.get("responseLogprobs").filter(|v| !v.is_null()) {
        req.set_param("logprobs", Value::Bool(truthy(v)));
    } else if let Some(v) = g.get("response_logprobs").filter(|v| !v.is_null()) {
        req.set_param("logprobs", Value::Bool(truthy(v)));
    }
    if let Some(v) = g.get("logprobs").filter(|v| !v.is_null()) {
        req.set_param("top_logprobs", v.clone());
    }
    if let Some(rf) = gemini_response_format(&g) {
        req.set_param("response_format", rf);
    }
    if let Some(v) = g.get("thinkingConfig").or_else(|| g.get("thinking_config")) {
        req.set_param("thinking_config", v.clone());
    }
    if let Some(v) = body.get("safetySettings").or_else(|| body.get("safety_settings")) {
        req.set_param("safety_settings", v.clone());
    }

    // tools
    let mut tools: Vec<Value> = Vec::new();
    if let Some(list) = body.get("tools").and_then(Value::as_array) {
        for t in list {
            let decls = t
                .get("functionDeclarations")
                .or_else(|| t.get("function_declarations"))
                .and_then(Value::as_array);
            let Some(decls) = decls else { continue };
            for fd in decls {
                let params = fd
                    .get("parameters")
                    .or_else(|| fd.get("parametersJsonSchema"))
                    .or_else(|| fd.get("parameters_json_schema"))
                    .cloned()
                    .unwrap_or_else(|| Obj::new().set_str("type", "object").build());
                let mut function = Obj::new();
                function.set("name", fd.get("name").cloned().unwrap_or(Value::String(String::new())));
                function.set_str("description", fd.get("description").and_then(Value::as_str).unwrap_or(""));
                function.set("parameters", params);
                let mut wrapped = Obj::new();
                wrapped.set_str("type", "function");
                wrapped.set("function", function.build());
                tools.push(wrapped.build());
            }
        }
    }
    if !tools.is_empty() {
        req.tools = Some(Value::Array(tools));
    }

    if let Some(tcfg) = body
        .get("toolConfig")
        .and_then(|c| c.get("functionCallingConfig"))
        .or_else(|| body.get("tool_config").and_then(|c| c.get("function_calling_config")))
    {
        let mode = tcfg.get("mode").and_then(Value::as_str).unwrap_or("AUTO").to_ascii_uppercase();
        match mode.as_str() {
            "ANY" => {
                let allowed = tcfg.get("allowedFunctionNames").and_then(Value::as_array);
                req.tool_choice = match allowed {
                    Some(names) if names.len() == 1 => {
                        let mut function = Obj::new();
                        function.set_str("name", names[0].as_str().unwrap_or(""));
                        let mut o = Obj::new();
                        o.set_str("type", "function");
                        o.set("function", function.build());
                        Some(o.build())
                    }
                    _ => Some(Value::String("required".to_string())),
                };
            }
            "NONE" => req.tool_choice = Some(Value::String("none".to_string())),
            _ => req.tool_choice = Some(Value::String("auto".to_string())),
        }
    }

    let mut done = with_extra(req, body, CONSUMED, Dialect::Gemini);
    if let Some(extra) = gen_config_extra(&g) {
        done.extra.get_or_insert_with(Map::new).insert("generationConfig".to_string(), extra);
    }
    done
}

fn image_part(url: &str) -> Value {
    let mut img = Obj::new();
    img.set_str("url", url);
    let mut part = Obj::new();
    part.set_str("type", "image_url");
    part.set("image_url", img.build());
    part.build()
}

/// `geminiResponseFormat`: `responseSchema` wins over `responseMimeType`.
pub fn gemini_response_format(g: &Value) -> Option<Value> {
    if let Some(schema) = g.get("responseSchema").or_else(|| g.get("response_schema")) {
        if schema.is_object() {
            let mut js = Obj::new();
            js.set_str("name", "output");
            js.set("schema", schema.clone());
            let mut out = Obj::new();
            out.set_str("type", "json_schema");
            out.set("json_schema", js.build());
            return Some(out.build());
        }
    }
    let mime = g.get("responseMimeType").or_else(|| g.get("response_mime_type")).and_then(Value::as_str)?;
    if mime.to_ascii_lowercase().contains("json") {
        return Some(Obj::new().set_str("type", "json_object").build());
    }
    None
}

/// Generation parameters Gemini understands but this gateway does not model explicitly.
fn gen_config_extra(g: &Value) -> Option<Value> {
    const KNOWN: &[&str] = &[
        "temperature",
        "topP",
        "top_p",
        "topK",
        "top_k",
        "maxOutputTokens",
        "max_output_tokens",
        "stopSequences",
        "stop_sequences",
        "candidateCount",
        "candidate_count",
        "presencePenalty",
        "presence_penalty",
        "frequencyPenalty",
        "frequency_penalty",
        "seed",
        "responseMimeType",
        "response_mime_type",
        "responseSchema",
        "response_schema",
        "thinkingConfig",
        "thinking_config",
        "responseLogprobs",
        "response_logprobs",
        "logprobs",
    ];
    let obj = g.as_object()?;
    let mut out = Map::new();
    for (k, v) in obj {
        if KNOWN.contains(&k.as_str()) {
            continue;
        }
        out.insert(k.clone(), v.clone());
    }
    if out.is_empty() { None } else { Some(Value::Object(out)) }
}

pub fn effort_to_budget(effort: &str) -> f64 {
    match effort.to_ascii_lowercase().as_str() {
        "minimal" => 1024.0,
        "low" => 2048.0,
        "medium" => 8192.0,
        "high" => 16384.0,
        "xhigh" => 24576.0,
        _ => 0.0,
    }
}

pub fn build(req: &Request) -> Value {
    let mut contents: Vec<(String, Vec<Value>)> = Vec::new();
    let mut name_by_id: Map<String, Value> = Map::new();
    let mut sys_parts: Vec<String> = Vec::new();

    let mut push = |role: &str, parts: Vec<Value>, contents: &mut Vec<(String, Vec<Value>)>| {
        if parts.is_empty() {
            return;
        }
        if let Some(last) = contents.last_mut() {
            if last.0 == role {
                last.1.extend(parts);
                return;
            }
        }
        contents.push((role.to_string(), parts));
    };

    for m in &req.messages {
        match m.role {
            Role::System => {
                let s = to_text(&m.content);
                if !s.is_empty() {
                    sys_parts.push(s);
                }
            }
            Role::Tool => {
                let name = m
                    .name
                    .clone()
                    .or_else(|| {
                        m.tool_call_id
                            .as_ref()
                            .and_then(|id| name_by_id.get(id))
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                    .unwrap_or_else(|| "function".to_string());
                let resp = match safe_parse(&to_text(&m.content)) {
                    Some(Value::Object(map)) => Value::Object(map),
                    Some(other) => Obj::new().set("result", other).build(),
                    None => Obj::new().set_str("result", "").build(),
                };
                let mut fr = Obj::new();
                fr.set_str("name", &name);
                fr.set("response", resp);
                let mut part = Obj::new();
                part.set("functionResponse", fr.build());
                push("user", vec![part.build()], &mut contents);
            }
            Role::Assistant => {
                let mut parts = blocks_to_gemini_parts(&m.content);
                for tc in &m.tool_calls {
                    if let Some(id) = &tc.id {
                        name_by_id.insert(id.clone(), Value::String(tc.name.clone()));
                    }
                    let args = tc.arguments_as_object();
                    let mut fc = Obj::new();
                    fc.set_str("name", &tc.name);
                    fc.set("args", args);
                    let mut part = Obj::new();
                    part.set("functionCall", fc.build());
                    parts.push(part.build());
                }
                push("model", parts, &mut contents);
            }
            Role::User => push("user", blocks_to_gemini_parts(&m.content), &mut contents),
        }
    }

    if contents.is_empty() {
        contents.push((
            "user".to_string(),
            vec![Obj::new().set_str("text", " ").build()],
        ));
    }

    let mut body = Obj::new();
    body.set(
        "contents",
        Value::Array(
            contents
                .iter()
                .map(|(role, parts)| Obj::new().set_str("role", role).set("parts", Value::Array(parts.clone())).build())
                .collect(),
        ),
    );
    if !sys_parts.is_empty() {
        let mut si = Obj::new();
        si.set("parts", Value::Array(vec![Obj::new().set_str("text", &sys_parts.join("\n")).build()]));
        body.set("systemInstruction", si.build());
    }

    let mut gc = Obj::new();
    gc.set_opt("temperature", req.temperature.clone());
    gc.set_opt("topP", req.top_p.clone());
    gc.set_opt("maxOutputTokens", req.max_tokens.clone());
    if let Some(stop) = &req.stop {
        if !stop.is_empty() {
            gc.set("stopSequences", Value::Array(stop.iter().cloned().map(Value::String).collect()));
        }
    }
    gc.set_opt("topK", req.param("top_k").cloned());
    gc.set_opt("candidateCount", req.param("n").cloned());
    gc.set_opt("presencePenalty", req.param("presence_penalty").cloned());
    gc.set_opt("frequencyPenalty", req.param("frequency_penalty").cloned());
    gc.set_opt("seed", req.param("seed").cloned());
    if let Some(lp) = req.param("logprobs") {
        gc.set_bool("responseLogprobs", truthy(lp));
    }
    gc.set_opt("logprobs", req.param("top_logprobs").cloned());

    if let Some(rf) = req.param("response_format") {
        let schema = if rf.get("type").and_then(Value::as_str) == Some("json_schema") {
            rf.get("json_schema").and_then(|j| j.get("schema")).or_else(|| rf.get("schema")).cloned()
        } else {
            None
        };
        if let Some(schema) = schema {
            gc.set_str("responseMimeType", "application/json");
            gc.set("responseSchema", schema);
        } else if rf.get("type").and_then(Value::as_str) == Some("json_object") {
            gc.set_str("responseMimeType", "application/json");
        }
    }

    if let Some(tc) = req.param("thinking_config").filter(|v| v.is_object()) {
        gc.set("thinkingConfig", tc.clone());
    } else if let Some(think) = req.param("thinking").filter(|t| t.get("type").and_then(Value::as_str) == Some("enabled")) {
        let budget = think.get("budget_tokens").and_then(Value::as_f64).unwrap_or(0.0);
        if budget > 0.0 {
            let mut c = Obj::new();
            c.set("thinkingBudget", number(budget.min(24576.0)));
            gc.set("thinkingConfig", c.build());
        }
    } else if let Some(effort) = req.param_str("reasoning_effort") {
        let budget = effort_to_budget(effort);
        if budget > 0.0 {
            let mut c = Obj::new();
            c.set("thinkingBudget", number(budget.min(24576.0)));
            gc.set("thinkingConfig", c.build());
        }
    }

    // Same-dialect passthrough of generationConfig fields this build never touched.
    if req.client == Dialect::Gemini {
        if let Some(extra_gc) = req.extra.as_ref().and_then(|e| e.get("generationConfig")).and_then(Value::as_object) {
            for (k, v) in extra_gc {
                if !gc.has(k) {
                    gc.set(k, v.clone());
                }
            }
        }
    }
    if !gc.is_empty() {
        body.set("generationConfig", gc.build());
    }

    if let Some(tools) = req.tools.as_ref().and_then(Value::as_array) {
        if !tools.is_empty() {
            let decls = tools
                .iter()
                .map(|t| {
                    let function = t.get("function").cloned().unwrap_or(Value::Null);
                    let mut d = Obj::new();
                    d.set("name", function.get("name").cloned().unwrap_or(Value::Null));
                    d.set_str("description", function.get("description").and_then(Value::as_str).unwrap_or(""));
                    d.set(
                        "parameters",
                        function.get("parameters").cloned().unwrap_or_else(|| Obj::new().set_str("type", "object").build()),
                    );
                    d.build()
                })
                .collect::<Vec<_>>();
            let mut wrapper = Obj::new();
            wrapper.set("functionDeclarations", Value::Array(decls));
            body.set("tools", Value::Array(vec![wrapper.build()]));

            let mut mode: Option<&str> = None;
            let mut allowed: Option<Value> = None;
            match &req.tool_choice {
                Some(Value::String(s)) if s == "auto" => mode = Some("AUTO"),
                Some(Value::String(s)) if s == "required" => mode = Some("ANY"),
                Some(Value::String(s)) if s == "none" => mode = Some("NONE"),
                Some(Value::Object(m)) => {
                    if let Some(name) = m.get("function").and_then(|f| f.get("name")).and_then(Value::as_str) {
                        mode = Some("ANY");
                        allowed = Some(Value::Array(vec![Value::String(name.to_string())]));
                    }
                }
                _ => {}
            }
            if let Some(mode) = mode {
                let mut fcc = Obj::new();
                fcc.set_str("mode", mode);
                if let Some(allowed) = allowed {
                    fcc.set("allowedFunctionNames", allowed);
                }
                let mut cfg = Obj::new();
                cfg.set("functionCallingConfig", fcc.build());
                body.set("toolConfig", cfg.build());
            }
        }
    }

    if let Some(ss) = req.param("safety_settings").filter(|v| v.as_array().map(|a| !a.is_empty()).unwrap_or(false)) {
        body.set("safetySettings", ss.clone());
    }

    let mut built = body.build();
    merge_extra(&mut built, req, Dialect::Gemini);
    built
}

pub fn blocks_to_gemini_parts(content: &Value) -> Vec<Value> {
    match content {
        Value::String(s) => {
            if s.is_empty() {
                Vec::new()
            } else {
                vec![Obj::new().set_str("text", s).build()]
            }
        }
        Value::Array(parts) => {
            let mut out = Vec::new();
            for p in parts {
                match p.get("type").and_then(Value::as_str).unwrap_or("") {
                    "text" => {
                        if let Some(text) = p.get("text").and_then(Value::as_str) {
                            out.push(Obj::new().set_str("text", text).build());
                        }
                    }
                    "image_url" => {
                        let Some(url) = p.get("image_url").and_then(|i| i.get("url")).and_then(Value::as_str) else {
                            continue;
                        };
                        if let Some((mime, data)) = crate::dialect::claude::split_data_url(url) {
                            let mut inline = Obj::new();
                            inline.set_str("mimeType", mime);
                            inline.set_str("data", data);
                            out.push(Obj::new().set("inlineData", inline.build()).build());
                        } else {
                            let mut file = Obj::new();
                            file.set_str("fileUri", url);
                            out.push(Obj::new().set("fileData", file.build()).build());
                        }
                    }
                    _ => {}
                }
            }
            out
        }
        _ => Vec::new(),
    }
}

pub fn parse_response(j: &Value) -> Response {
    let cand = j
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .cloned()
        .unwrap_or(Value::Null);

    let mut text = String::new();
    let mut reasoning: Vec<String> = Vec::new();
    let mut tool_calls: Vec<ToolCall> = Vec::new();
    if let Some(parts) = cand.get("content").and_then(|c| c.get("parts")).and_then(Value::as_array) {
        for p in parts {
            if let Some(t) = p.get("text").and_then(Value::as_str) {
                if p.get("thought").map(truthy).unwrap_or(false) {
                    reasoning.push(t.to_string());
                } else {
                    text.push_str(t);
                }
                continue;
            }
            if let Some(call) = p.get("functionCall").or_else(|| p.get("function_call")) {
                let name = call.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                let args = call.get("args").cloned().unwrap_or(Value::Object(Map::new()));
                tool_calls.push(ToolCall::new(Some(rand_id("call_")), name, args.to_string()));
            }
        }
    }

    let u = j.get("usageMetadata").or_else(|| j.get("usage_metadata")).cloned().unwrap_or(Value::Null);
    let cached = u
        .get("cachedContentTokenCount")
        .or_else(|| u.get("cached_content_token_count"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let finish_raw = cand
        .get("finishReason")
        .or_else(|| cand.get("finish_reason"))
        .and_then(Value::as_str)
        .unwrap_or("STOP");
    let mut finish = default_finish(FinishReason::from_gemini(finish_raw));
    if !tool_calls.is_empty() {
        finish = FinishReason::ToolCalls;
    }

    Response {
        text,
        reasoning: if reasoning.is_empty() { None } else { Some(reasoning.join("\n")) },
        tool_calls,
        finish,
        usage: Usage {
            input: u
                .get("promptTokenCount")
                .or_else(|| u.get("prompt_token_count"))
                .and_then(Value::as_u64)
                .unwrap_or(0),
            output: u
                .get("candidatesTokenCount")
                .or_else(|| u.get("candidates_token_count"))
                .and_then(Value::as_u64)
                .unwrap_or(0),
            cached,
            cache_read: Some(cached),
            cache_write: None,
            reasoning: u
                .get("thoughtsTokenCount")
                .or_else(|| u.get("thoughts_token_count"))
                .and_then(Value::as_u64)
                .unwrap_or(0),
        },
    }
}

pub fn gemini_usage(u: &Usage) -> Value {
    let mut out = Obj::new();
    let input = u.input as i64;
    let output = u.output as i64;
    out.set_num("promptTokenCount", input);
    out.set_num("candidatesTokenCount", output);
    out.set_num("totalTokenCount", input + output);
    let cached = u.effective_cached();
    if cached > 0 {
        out.set_num("cachedContentTokenCount", cached as i64);
    }
    if u.reasoning > 0 {
        out.set_num("thoughtsTokenCount", u.reasoning as i64);
    }
    out.build()
}

pub fn build_response(resp: &Response, model: &str) -> Value {
    let mut parts = Vec::new();
    if let Some(reasoning) = &resp.reasoning {
        parts.push(Obj::new().set_str("text", reasoning).set_bool("thought", true).build());
    }
    if !resp.text.is_empty() {
        parts.push(Obj::new().set_str("text", &resp.text).build());
    }
    for tc in &resp.tool_calls {
        let mut fc = Obj::new();
        fc.set_str("name", &tc.name);
        fc.set("args", tc.arguments_as_object());
        parts.push(Obj::new().set("functionCall", fc.build()).build());
    }
    if parts.is_empty() {
        parts.push(Obj::new().set_str("text", "").build());
    }

    let mut content = Obj::new();
    content.set_str("role", "model");
    content.set("parts", Value::Array(parts));

    let mut cand = Obj::new();
    cand.set("content", content.build());
    cand.set_str("finishReason", resp.finish.to_gemini());
    cand.set_num("index", 0);

    let mut out = Obj::new();
    out.set("candidates", Value::Array(vec![cand.build()]));
    out.set("usageMetadata", gemini_usage(&resp.usage));
    out.set_str("modelVersion", model);
    out.build()
}
