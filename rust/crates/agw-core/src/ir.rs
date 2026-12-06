//! The canonical IR: the single shape every dialect is translated into and out of.
//!
//! It mirrors the object documented at the top of `../convert.js`:
//!
//! ```text
//! request : model, stream, messages[], temperature, top_p, max_tokens, stop, tools, tool_choice,
//!           <pass-through params>, extra (client fields this gateway never interpreted)
//! message : role, content (string | parts[]), name, tool_call_id, tool_calls[]
//! response: text, reasoning, tool_calls[], finish_reason, usage
//! events  : start | text | reasoning | tool_start | tool_delta | end
//! ```
//!
//! `Option<Value>` is deliberate: the Node code distinguishes `undefined` (key absent)
//! from `null` (key present, null value), and a client that sends `"temperature": null`
//! must see that null travel all the way to a same-dialect upstream.

use serde_json::{Map, Number, Value};

use crate::util::Obj;

/// Wire dialect of one side of the conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Dialect {
    OpenAi,
    Claude,
    Gemini,
    Responses,
}

impl Dialect {
    /// The value the Node code stores in `_clientFormat` (also used in logs).
    pub fn as_str(self) -> &'static str {
        match self {
            Dialect::OpenAi => "openai",
            Dialect::Claude => "claude",
            Dialect::Gemini => "gemini",
            Dialect::Responses => "openai-responses",
        }
    }

    pub fn channel_type(self) -> &'static str {
        match self {
            Dialect::OpenAi | Dialect::Responses => "openai",
            Dialect::Claude => "claude",
            Dialect::Gemini => "gemini",
        }
    }

    /// `type` field of a channel in config.json — only three names, Responses rides on openai.
    pub fn from_channel_type(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "openai" => Some(Dialect::OpenAi),
            "claude" => Some(Dialect::Claude),
            "gemini" => Some(Dialect::Gemini),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "system" | "developer" => Some(Role::System),
            "user" => Some(Role::User),
            "assistant" => Some(Role::Assistant),
            "tool" | "function" => Some(Role::Tool),
            _ => None,
        }
    }
}

/// One tool call. `arguments` is JSON *text*, exactly as both OpenAI and this IR carry it;
/// the Node code keeps it as a string and only parses it when a dialect needs an object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolCall {
    pub id: Option<String>,
    pub name: String,
    pub arguments: String,
}

impl ToolCall {
    pub fn new(id: Option<String>, name: impl Into<String>, arguments: impl Into<String>) -> Self {
        ToolCall { id, name: name.into(), arguments: arguments.into() }
    }

    pub fn to_value(&self) -> Value {
        let mut function = Obj::new();
        function.set_str("name", &self.name);
        function.set_str("arguments", &self.arguments);

        let mut out = Obj::new();
        out.set_opt("id", self.id.clone().map(Value::String));
        out.set_str("type", "function");
        out.set("function", function.build());
        out.build()
    }

    /// `input` object for Claude/Gemini; a non-object argument payload is wrapped as `{value: ...}`.
    pub fn arguments_as_object(&self) -> Value {
        match crate::util::safe_parse(&self.arguments) {
            Some(Value::Object(m)) => Value::Object(m),
            Some(other) => {
                let mut o = Obj::new();
                o.set("value", other);
                o.build()
            }
            None => Value::Object(Map::new()),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Message {
    pub role: Role,
    /// `string | [{type:"text",text} | {type:"image_url",image_url:{url}}]`
    pub content: Value,
    pub name: Option<String>,
    pub tool_call_id: Option<String>,
    pub tool_calls: Vec<ToolCall>,
}

impl Message {
    pub fn new(role: Role, content: Value) -> Self {
        Message { role, content, name: None, tool_call_id: None, tool_calls: Vec::new() }
    }

    pub fn text(role: Role, text: impl Into<String>) -> Self {
        Message::new(role, Value::String(text.into()))
    }

    pub fn with_tool_call_id(mut self, id: Option<String>) -> Self {
        self.tool_call_id = id;
        self
    }

    pub fn with_name(mut self, name: Option<String>) -> Self {
        self.name = name;
        self
    }

    pub fn with_tool_calls(mut self, calls: Vec<ToolCall>) -> Self {
        self.tool_calls = calls;
        self
    }

    pub fn to_value(&self) -> Value {
        let mut out = Obj::new();
        out.set_str("role", self.role.as_str());
        out.set("content", self.content.clone());
        out.set_opt("name", self.name.clone().map(Value::String));
        out.set_opt("tool_call_id", self.tool_call_id.clone().map(Value::String));
        if !self.tool_calls.is_empty() {
            out.set("tool_calls", Value::Array(self.tool_calls.iter().map(ToolCall::to_value).collect()));
        }
        out.build()
    }
}

/// Generation parameters carried through untouched. The list is `PARAM_FIELDS` in `../convert.js`;
/// a field this gateway has never heard of still reaches a same-dialect upstream through `extra`.
pub const PARAM_FIELDS: &[&str] = &[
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

#[derive(Clone, Debug, PartialEq)]
pub struct Request {
    pub model: String,
    pub stream: bool,
    pub messages: Vec<Message>,
    pub temperature: Option<Value>,
    pub top_p: Option<Value>,
    pub max_tokens: Option<Value>,
    pub stop: Option<Vec<String>>,
    pub tools: Option<Value>,
    pub tool_choice: Option<Value>,
    pub params: Map<String, Value>,
    pub extra: Option<Map<String, Value>>,
    pub client: Dialect,
}

impl Request {
    pub fn new(model: impl Into<String>, client: Dialect) -> Self {
        Request {
            model: model.into(),
            stream: false,
            messages: Vec::new(),
            temperature: None,
            top_p: None,
            max_tokens: None,
            stop: None,
            tools: None,
            tool_choice: None,
            params: Map::new(),
            extra: None,
            client,
        }
    }

    pub fn param(&self, key: &str) -> Option<&Value> {
        self.params.get(key)
    }

    pub fn set_param(&mut self, key: &str, value: Value) {
        self.params.insert(key.to_string(), value);
    }

    pub fn set_param_opt(&mut self, key: &str, value: Option<Value>) {
        if let Some(v) = value {
            self.params.insert(key.to_string(), v);
        }
    }

    /// Numeric parameter as `f64` (JSON numbers only, matching `Number(x)` on the Node side).
    pub fn param_f64(&self, key: &str) -> Option<f64> {
        match self.params.get(key) {
            Some(Value::Number(n)) => n.as_f64(),
            _ => None,
        }
    }

    pub fn param_str(&self, key: &str) -> Option<&str> {
        self.params.get(key).and_then(Value::as_str)
    }

    pub fn to_value(&self) -> Value {
        let mut out = Obj::new();
        out.set_str("model", &self.model);
        out.set_bool("stream", self.stream);
        out.set("messages", Value::Array(self.messages.iter().map(Message::to_value).collect()));
        out.set_opt("temperature", self.temperature.clone());
        out.set_opt("top_p", self.top_p.clone());
        out.set_opt("max_tokens", self.max_tokens.clone());
        if let Some(stop) = &self.stop {
            out.set("stop", Value::Array(stop.iter().cloned().map(Value::String).collect()));
        }
        out.set_opt("tools", self.tools.clone());
        out.set_opt("tool_choice", self.tool_choice.clone());
        for (k, v) in &self.params {
            out.set(k, v.clone());
        }
        out.set_str("_clientFormat", self.client.as_str());
        if let Some(extra) = &self.extra {
            if !extra.is_empty() {
                out.set("extra", Value::Object(extra.clone()));
            }
        }
        out.build()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    /// Sum of cache read + cache write, as `convert.js` reports `cached`.
    pub cached: u64,
    pub cache_read: Option<u64>,
    pub cache_write: Option<u64>,
    pub reasoning: u64,
}

impl Usage {
    pub fn effective_cached(&self) -> u64 {
        self.cache_read.unwrap_or(self.cached)
    }

    pub fn to_value(&self) -> Value {
        let mut out = Obj::new();
        out.set_num("input", self.input as i64);
        out.set_num("output", self.output as i64);
        out.set_num("cached", self.cached as i64);
        if let Some(read) = self.cache_read {
            out.set_num("cacheRead", read as i64);
        }
        if let Some(write) = self.cache_write {
            out.set_num("cacheWrite", write as i64);
        }
        out.set_num("reasoning", self.reasoning as i64);
        out.build()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FinishReason {
    Stop,
    Length,
    ToolCalls,
    ContentFilter,
}

impl FinishReason {
    pub fn as_str(self) -> &'static str {
        match self {
            FinishReason::Stop => "stop",
            FinishReason::Length => "length",
            FinishReason::ToolCalls => "tool_calls",
            FinishReason::ContentFilter => "content_filter",
        }
    }

    /// OpenAI's `finish_reason` vocabulary → canonical. `function_call` is the pre-2023 spelling.
    pub fn from_openai(s: &str) -> Option<Self> {
        match s {
            "stop" => Some(FinishReason::Stop),
            "length" => Some(FinishReason::Length),
            "tool_calls" | "function_call" => Some(FinishReason::ToolCalls),
            "content_filter" => Some(FinishReason::ContentFilter),
            _ => None,
        }
    }

    /// Claude's `stop_reason` → canonical.
    pub fn from_claude(s: &str) -> Option<Self> {
        match s {
            "end_turn" | "stop_sequence" => Some(FinishReason::Stop),
            "max_tokens" => Some(FinishReason::Length),
            "tool_use" => Some(FinishReason::ToolCalls),
            "refusal" => Some(FinishReason::ContentFilter),
            _ => None,
        }
    }

    /// Gemini's `finishReason` → canonical.
    pub fn from_gemini(s: &str) -> Option<Self> {
        match s.to_ascii_uppercase().as_str() {
            "STOP" => Some(FinishReason::Stop),
            "MAX_TOKENS" => Some(FinishReason::Length),
            "SAFETY" | "RECITATION" | "PROHIBITED_CONTENT" | "BLOCKLIST" | "SPII" => {
                Some(FinishReason::ContentFilter)
            }
            _ => None,
        }
    }

    pub fn to_claude(self) -> &'static str {
        match self {
            FinishReason::Stop => "end_turn",
            FinishReason::Length => "max_tokens",
            FinishReason::ToolCalls => "tool_use",
            FinishReason::ContentFilter => "refusal",
        }
    }

    pub fn to_gemini(self) -> &'static str {
        match self {
            FinishReason::Stop | FinishReason::ToolCalls => "STOP",
            FinishReason::Length => "MAX_TOKENS",
            FinishReason::ContentFilter => "SAFETY",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Response {
    pub text: String,
    pub reasoning: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    pub finish: FinishReason,
    pub usage: Usage,
}

impl Response {
    pub fn to_value(&self) -> Value {
        let mut out = Obj::new();
        out.set_str("text", &self.text);
        out.set_opt("reasoning", self.reasoning.clone().map(Value::String));
        if !self.tool_calls.is_empty() {
            out.set("tool_calls", Value::Array(self.tool_calls.iter().map(ToolCall::to_value).collect()));
        }
        out.set_str("finish_reason", self.finish.as_str());
        out.set("usage", self.usage.to_value());
        out.build()
    }
}

/// A canonical streaming event. The Node hub emits exactly these six shapes.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Start { input: u64, cached: u64 },
    Text(String),
    Reasoning(String),
    ToolStart { index: usize, id: String, name: String },
    ToolDelta { index: usize, json: String },
    End { finish: FinishReason, usage: Usage },
}

impl Event {
    pub fn to_value(&self) -> Value {
        let mut out = Obj::new();
        match self {
            Event::Start { input, cached } => {
                out.set_str("type", "start");
                let mut u = Obj::new();
                u.set_num("input", *input as i64);
                u.set_num("cached", *cached as i64);
                out.set("usage", u.build());
            }
            Event::Text(t) => {
                out.set_str("type", "text");
                out.set_str("t", t);
            }
            Event::Reasoning(t) => {
                out.set_str("type", "reasoning");
                out.set_str("t", t);
            }
            Event::ToolStart { index, id, name } => {
                out.set_str("type", "tool_start");
                out.set_num("i", *index as i64);
                out.set_str("id", id);
                out.set_str("name", name);
            }
            Event::ToolDelta { index, json } => {
                out.set_str("type", "tool_delta");
                out.set_num("i", *index as i64);
                out.set_str("s", json);
            }
            Event::End { finish, usage } => {
                out.set_str("type", "end");
                out.set_str("finish_reason", finish.as_str());
                out.set("usage", usage.to_value());
            }
        }
        out.build()
    }
}

/// Helper for tests and for builders that need a JSON integer from an optional IR value.
pub fn value_as_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

pub fn number(f: f64) -> Value {
    crate::util::json_number(f)
}

pub fn json_usize(n: usize) -> Value {
    Value::Number(Number::from(n as u64))
}
