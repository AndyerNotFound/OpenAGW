//! Canonical events → the client's own streaming wire format (`makeWriter` /
//! `makeResponsesWriter` in `../convert.js`).
//!
//! A writer is a state machine over [`Event`]s; the sink is whatever the gateway happens to
//! be writing to (an mpsc channel towards hyper, a `Vec<u8>` in tests). Nothing here blocks,
//! and every writer ends the response exactly once — after `end`, later events are ignored.

use serde_json::{Map, Value};

use crate::dialect::gemini::gemini_usage;
use crate::dialect::openai::openai_usage;
use crate::dialect::responses::responses_usage;
use crate::ir::{Dialect, Event, FinishReason, Usage};
use crate::stream::to_json_text;
use crate::util::{rand_id, safe_parse, Obj};

pub trait ClientSink {
    fn write(&mut self, text: &str);
    fn end(&mut self);
}

/// Test sink: keeps everything in one string.
#[derive(Default)]
pub struct StringSink {
    pub body: String,
    pub ended: bool,
}

impl ClientSink for StringSink {
    fn write(&mut self, text: &str) {
        self.body.push_str(text);
    }

    fn end(&mut self) {
        self.ended = true;
    }
}

fn sse_data(sink: &mut dyn ClientSink, obj: &Value) {
    sink.write(&format!("data: {}\n\n", to_json_text(obj)));
}

fn sse_event(sink: &mut dyn ClientSink, name: &str, obj: &Value) {
    sink.write(&format!("event: {name}\ndata: {}\n\n", to_json_text(obj)));
}

pub enum ClientWriter {
    OpenAi(Box<OpenAiWriter>),
    Claude(Box<ClaudeWriter>),
    Gemini(Box<GeminiWriter>),
    Responses(Box<ResponsesWriter>),
}

impl ClientWriter {
    pub fn new(dialect: Dialect, model: &str, gemini_array: bool) -> Self {
        match dialect {
            Dialect::OpenAi => ClientWriter::OpenAi(Box::new(OpenAiWriter::new(model))),
            Dialect::Claude => ClientWriter::Claude(Box::new(ClaudeWriter::new(model))),
            Dialect::Gemini => ClientWriter::Gemini(Box::new(GeminiWriter::new(model, gemini_array))),
            Dialect::Responses => ClientWriter::Responses(Box::new(ResponsesWriter::new(model))),
        }
    }

    pub fn on_event(&mut self, ev: &Event, sink: &mut dyn ClientSink) {
        match self {
            ClientWriter::OpenAi(w) => w.on_event(ev, sink),
            ClientWriter::Claude(w) => w.on_event(ev, sink),
            ClientWriter::Gemini(w) => w.on_event(ev, sink),
            ClientWriter::Responses(w) => w.on_event(ev, sink),
        }
    }
}

// ------------------------------------------------------------------ OpenAI chat chunks

pub struct OpenAiWriter {
    id: String,
    created: u64,
    model: String,
    first_chunk: bool,
    ended: bool,
}

impl OpenAiWriter {
    pub fn new(model: &str) -> Self {
        OpenAiWriter {
            id: rand_id("chatcmpl-"),
            created: crate::util::now_sec(),
            model: model.to_string(),
            first_chunk: true,
            ended: false,
        }
    }

    fn chunk(&self, sink: &mut dyn ClientSink, delta: Value, finish: Option<&str>) {
        let mut choice = Obj::new();
        choice.set_num("index", 0);
        choice.set("delta", delta);
        choice.set("finish_reason", finish.map(|f| Value::String(f.to_string())).unwrap_or(Value::Null));
        let mut out = Obj::new();
        out.set_str("id", &self.id);
        out.set_str("object", "chat.completion.chunk");
        out.set_num("created", self.created as i64);
        out.set_str("model", &self.model);
        out.set("choices", Value::Array(vec![choice.build()]));
        sse_data(sink, &out.build());
    }

    fn ensure_first(&mut self, sink: &mut dyn ClientSink) {
        if self.first_chunk {
            self.first_chunk = false;
            let mut delta = Obj::new();
            delta.set_str("role", "assistant");
            delta.set_str("content", "");
            self.chunk(sink, delta.build(), None);
        }
    }

    pub fn on_event(&mut self, ev: &Event, sink: &mut dyn ClientSink) {
        if self.ended {
            return;
        }
        match ev {
            Event::Text(t) => {
                self.ensure_first(sink);
                let mut d = Obj::new();
                d.set_str("content", t);
                self.chunk(sink, d.build(), None);
            }
            Event::Reasoning(t) => {
                self.ensure_first(sink);
                let mut d = Obj::new();
                d.set_str("reasoning_content", t);
                self.chunk(sink, d.build(), None);
            }
            Event::ToolStart { index, id, name } => {
                let mut function = Obj::new();
                function.set_str("name", name);
                function.set_str("arguments", "");
                let mut call = Obj::new();
                call.set_num("index", *index as i64);
                call.set_str("id", id);
                call.set_str("type", "function");
                call.set("function", function.build());
                let mut d = Obj::new();
                d.set("tool_calls", Value::Array(vec![call.build()]));
                self.chunk(sink, d.build(), None);
            }
            Event::ToolDelta { index, json } => {
                let mut function = Obj::new();
                function.set_str("arguments", json);
                let mut call = Obj::new();
                call.set_num("index", *index as i64);
                call.set("function", function.build());
                let mut d = Obj::new();
                d.set("tool_calls", Value::Array(vec![call.build()]));
                self.chunk(sink, d.build(), None);
            }
            Event::End { finish, usage } => {
                self.ended = true;
                self.chunk(sink, Value::Object(Map::new()), Some(finish.as_str()));

                let mut out = Obj::new();
                out.set_str("id", &self.id);
                out.set_str("object", "chat.completion.chunk");
                out.set_num("created", self.created as i64);
                out.set_str("model", &self.model);
                out.set("choices", Value::Array(Vec::new()));
                out.set("usage", openai_usage(usage));
                sse_data(sink, &out.build());
                sink.write("data: [DONE]\n\n");
                sink.end();
            }
            Event::Start { .. } => {}
        }
    }
}

// ------------------------------------------------------------------ Claude Messages

#[derive(Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    Text,
    Thinking,
    Tool,
}

struct OpenBlock {
    kind: BlockKind,
    idx: usize,
    tool_index: usize,
}

pub struct ClaudeWriter {
    id: String,
    model: String,
    started: bool,
    saw_any: bool,
    next_block: usize,
    open: Option<OpenBlock>,
    usage: Usage,
    ended: bool,
}

impl ClaudeWriter {
    pub fn new(model: &str) -> Self {
        ClaudeWriter {
            id: rand_id("msg_"),
            model: model.to_string(),
            started: false,
            saw_any: false,
            next_block: 0,
            open: None,
            usage: Usage::default(),
            ended: false,
        }
    }

    fn ensure_start(&mut self, sink: &mut dyn ClientSink) {
        if self.started {
            return;
        }
        self.started = true;
        let mut usage = Obj::new();
        usage.set_num("input_tokens", self.usage.input as i64);
        usage.set_num("output_tokens", 1);
        if self.usage.cached > 0 {
            usage.set_num("cache_read_input_tokens", self.usage.cached as i64);
        }
        let mut message = Obj::new();
        message.set_str("id", &self.id);
        message.set_str("type", "message");
        message.set_str("role", "assistant");
        message.set_str("model", &self.model);
        message.set("content", Value::Array(Vec::new()));
        message.set("stop_reason", Value::Null);
        message.set("stop_sequence", Value::Null);
        message.set("usage", usage.build());

        let mut out = Obj::new();
        out.set_str("type", "message_start");
        out.set("message", message.build());
        sse_event(sink, "message_start", &out.build());

        let ping = Obj::new().set_str("type", "ping").build();
        sse_event(sink, "ping", &ping);
    }

    fn close_open(&mut self, sink: &mut dyn ClientSink) {
        if let Some(open) = self.open.take() {
            let mut out = Obj::new();
            out.set_str("type", "content_block_stop");
            out.set_num("index", open.idx as i64);
            sse_event(sink, "content_block_stop", &out.build());
        }
    }

    fn ensure(&mut self, kind: BlockKind, tool: Option<(usize, &str, &str)>, sink: &mut dyn ClientSink) -> usize {
        let tool_index = tool.map(|t| t.0).unwrap_or(0);
        if let Some(open) = &self.open {
            if open.kind == kind && (kind != BlockKind::Tool || open.tool_index == tool_index) {
                return open.idx;
            }
        }
        self.close_open(sink);
        let idx = self.next_block;
        self.next_block += 1;
        let mut block = Obj::new();
        match kind {
            BlockKind::Text => {
                block.set_str("type", "text");
                block.set_str("text", "");
            }
            BlockKind::Thinking => {
                block.set_str("type", "thinking");
                block.set_str("thinking", "");
            }
            BlockKind::Tool => {
                let (_, id, name) = tool.unwrap_or((0, "", ""));
                block.set_str("type", "tool_use");
                block.set_str("id", id);
                block.set_str("name", name);
                block.set("input", Value::Object(Map::new()));
            }
        }
        let mut out = Obj::new();
        out.set_str("type", "content_block_start");
        out.set_num("index", idx as i64);
        out.set("content_block", block.build());
        sse_event(sink, "content_block_start", &out.build());
        self.open = Some(OpenBlock { kind, idx, tool_index });
        idx
    }

    pub fn on_event(&mut self, ev: &Event, sink: &mut dyn ClientSink) {
        if self.ended {
            return;
        }
        match ev {
            Event::Start { input, cached } => {
                if *input > 0 {
                    self.usage.input = *input;
                }
                if *cached > 0 {
                    self.usage.cached = *cached;
                }
                self.ensure_start(sink);
            }
            Event::Text(t) => {
                self.saw_any = true;
                self.ensure_start(sink);
                let idx = self.ensure(BlockKind::Text, None, sink);
                let mut delta = Obj::new();
                delta.set_str("type", "text_delta");
                delta.set_str("text", t);
                let mut out = Obj::new();
                out.set_str("type", "content_block_delta");
                out.set_num("index", idx as i64);
                out.set("delta", delta.build());
                sse_event(sink, "content_block_delta", &out.build());
            }
            Event::Reasoning(t) => {
                self.saw_any = true;
                self.ensure_start(sink);
                let idx = self.ensure(BlockKind::Thinking, None, sink);
                let mut delta = Obj::new();
                delta.set_str("type", "thinking_delta");
                delta.set_str("thinking", t);
                let mut out = Obj::new();
                out.set_str("type", "content_block_delta");
                out.set_num("index", idx as i64);
                out.set("delta", delta.build());
                sse_event(sink, "content_block_delta", &out.build());
            }
            Event::ToolStart { index, id, name } => {
                self.saw_any = true;
                self.ensure_start(sink);
                self.ensure(BlockKind::Tool, Some((*index, id, name)), sink);
            }
            Event::ToolDelta { index, json } => {
                self.ensure_start(sink);
                let idx = self.ensure(BlockKind::Tool, Some((*index, "", "")), sink);
                let mut delta = Obj::new();
                delta.set_str("type", "input_json_delta");
                delta.set_str("partial_json", json);
                let mut out = Obj::new();
                out.set_str("type", "content_block_delta");
                out.set_num("index", idx as i64);
                out.set("delta", delta.build());
                sse_event(sink, "content_block_delta", &out.build());
            }
            Event::End { finish, usage } => {
                self.ended = true;
                self.ensure_start(sink);
                self.close_open(sink);
                if !self.saw_any {
                    let idx = self.next_block;
                    self.next_block += 1;
                    let mut block = Obj::new();
                    block.set_str("type", "text");
                    block.set_str("text", "");
                    let mut start = Obj::new();
                    start.set_str("type", "content_block_start");
                    start.set_num("index", idx as i64);
                    start.set("content_block", block.build());
                    sse_event(sink, "content_block_start", &start.build());

                    let mut stop = Obj::new();
                    stop.set_str("type", "content_block_stop");
                    stop.set_num("index", idx as i64);
                    sse_event(sink, "content_block_stop", &stop.build());
                }
                if usage.input > 0 {
                    self.usage.input = usage.input;
                }
                self.usage.output = usage.output;
                self.usage.cached = if usage.cached > 0 { usage.cached } else { self.usage.cached };

                let mut delta = Obj::new();
                delta.set_str("stop_reason", finish.to_claude());
                delta.set("stop_sequence", Value::Null);
                let mut u = Obj::new();
                u.set_num("output_tokens", usage.output as i64);
                if usage.cached > 0 {
                    u.set_num("cache_read_input_tokens", usage.cached as i64);
                }
                let mut out = Obj::new();
                out.set_str("type", "message_delta");
                out.set("delta", delta.build());
                out.set("usage", u.build());
                sse_event(sink, "message_delta", &out.build());

                let stop = Obj::new().set_str("type", "message_stop").build();
                sse_event(sink, "message_stop", &stop);
                sink.end();
            }
        }
    }
}

// ------------------------------------------------------------------ Gemini

pub struct GeminiWriter {
    array_mode: bool,
    first_array: bool,
    tool_buf: Option<(usize, String, String)>,
    ended: bool,
}

impl GeminiWriter {
    pub fn new(_model: &str, array_mode: bool) -> Self {
        GeminiWriter { array_mode, first_array: true, tool_buf: None, ended: false }
    }

    fn write_chunk(&mut self, sink: &mut dyn ClientSink, obj: &Value) {
        if self.array_mode {
            if self.first_array {
                self.first_array = false;
                sink.write(&format!("[{}", to_json_text(obj)));
            } else {
                sink.write(&format!(",{}", to_json_text(obj)));
            }
        } else {
            sse_data(sink, obj);
        }
    }

    fn flush_tool(&mut self, sink: &mut dyn ClientSink) {
        let Some((_, name, json)) = self.tool_buf.take() else { return };
        let args = match safe_parse(&json) {
            Some(Value::Object(m)) => Value::Object(m),
            Some(other) => Obj::new().set("value", other).build(),
            None => Value::Object(Map::new()),
        };
        let mut fc = Obj::new();
        fc.set_str("name", &name);
        fc.set("args", args);
        let mut part = Obj::new();
        part.set("functionCall", fc.build());
        let mut content = Obj::new();
        content.set_str("role", "model");
        content.set("parts", Value::Array(vec![part.build()]));
        let mut cand = Obj::new();
        cand.set("content", content.build());
        cand.set_num("index", 0);
        let mut out = Obj::new();
        out.set("candidates", Value::Array(vec![cand.build()]));
        self.write_chunk(sink, &out.build());
    }

    fn parts_chunk(&mut self, sink: &mut dyn ClientSink, part: Value) {
        let mut content = Obj::new();
        content.set_str("role", "model");
        content.set("parts", Value::Array(vec![part]));
        let mut cand = Obj::new();
        cand.set("content", content.build());
        cand.set_num("index", 0);
        let mut out = Obj::new();
        out.set("candidates", Value::Array(vec![cand.build()]));
        self.write_chunk(sink, &out.build());
    }

    pub fn on_event(&mut self, ev: &Event, sink: &mut dyn ClientSink) {
        if self.ended {
            return;
        }
        match ev {
            Event::Text(t) => {
                self.flush_tool(sink);
                self.parts_chunk(sink, Obj::new().set_str("text", t).build());
            }
            Event::Reasoning(t) => {
                self.flush_tool(sink);
                self.parts_chunk(sink, Obj::new().set_str("text", t).set_bool("thought", true).build());
            }
            Event::ToolStart { index, name, .. } => {
                self.flush_tool(sink);
                self.tool_buf = Some((*index, name.clone(), String::new()));
            }
            Event::ToolDelta { index, json } => {
                if let Some(buf) = self.tool_buf.as_mut() {
                    if buf.0 == *index {
                        buf.2.push_str(json);
                    }
                }
            }
            Event::End { finish, usage } => {
                self.ended = true;
                self.flush_tool(sink);
                let mut content = Obj::new();
                content.set_str("role", "model");
                content.set("parts", Value::Array(Vec::new()));
                let mut cand = Obj::new();
                cand.set("content", content.build());
                cand.set_str("finishReason", finish.to_gemini());
                cand.set_num("index", 0);
                let mut out = Obj::new();
                out.set("candidates", Value::Array(vec![cand.build()]));
                out.set("usageMetadata", gemini_usage(usage));
                self.write_chunk(sink, &out.build());
                if self.array_mode {
                    if self.first_array {
                        sink.write("[]");
                    } else {
                        sink.write("]");
                    }
                }
                sink.end();
            }
            Event::Start { .. } => {}
        }
    }
}

// ------------------------------------------------------------------ OpenAI Responses

struct ResponsesTool {
    id: String,
    call_id: String,
    name: String,
    out_idx: usize,
    args: String,
}

struct ResponsesReasoning {
    id: String,
    out_idx: usize,
    text: String,
}

pub struct ResponsesWriter {
    resp_id: String,
    msg_id: String,
    created: u64,
    model: String,
    started: bool,
    next_out_idx: usize,
    msg_out_idx: Option<usize>,
    msg_text: String,
    reasoning: Option<ResponsesReasoning>,
    tool: Option<ResponsesTool>,
    output: Vec<Value>,
    usage: Usage,
    ended: bool,
}

impl ResponsesWriter {
    pub fn new(model: &str) -> Self {
        ResponsesWriter {
            resp_id: rand_id("resp_"),
            msg_id: rand_id("msg_"),
            created: crate::util::now_sec(),
            model: model.to_string(),
            started: false,
            next_out_idx: 0,
            msg_out_idx: None,
            msg_text: String::new(),
            reasoning: None,
            tool: None,
            output: Vec::new(),
            usage: Usage::default(),
            ended: false,
        }
    }

    fn base_response(&self, status: &str) -> Value {
        let mut out = Obj::new();
        out.set_str("id", &self.resp_id);
        out.set_str("object", "response");
        out.set_num("created_at", self.created as i64);
        out.set_str("status", status);
        out.set_str("model", &self.model);
        out.set("output", Value::Array(Vec::new()));
        out.set("incomplete_details", Value::Null);
        out.set("instructions", Value::Null);
        out.set("metadata", Value::Object(Map::new()));
        out.set_bool("parallel_tool_calls", true);
        out.set("temperature", Value::Null);
        out.set("top_p", Value::Null);
        out.set("max_output_tokens", Value::Null);
        out.set("tools", Value::Array(Vec::new()));
        out.set_str("tool_choice", "auto");
        out.set("usage", Value::Null);
        out.set("error", Value::Null);
        out.build()
    }

    fn ensure_start(&mut self, sink: &mut dyn ClientSink) {
        if self.started {
            return;
        }
        self.started = true;
        let created = self.base_response("in_progress");
        sse_data(sink, &Obj::new().set_str("type", "response.created").set("response", created).build());
        let progress = self.base_response("in_progress");
        sse_data(sink, &Obj::new().set_str("type", "response.in_progress").set("response", progress).build());
    }

    fn ensure_msg(&mut self, sink: &mut dyn ClientSink) {
        if self.msg_out_idx.is_some() {
            return;
        }
        let idx = self.next_out_idx;
        self.next_out_idx += 1;
        self.msg_out_idx = Some(idx);

        let mut item = Obj::new();
        item.set_str("id", &self.msg_id);
        item.set_str("type", "message");
        item.set_str("status", "in_progress");
        item.set_str("role", "assistant");
        item.set("content", Value::Array(Vec::new()));
        let mut added = Obj::new();
        added.set_str("type", "response.output_item.added");
        added.set_num("output_index", idx as i64);
        added.set("item", item.build());
        sse_data(sink, &added.build());

        let mut part = Obj::new();
        part.set_str("type", "output_text");
        part.set_str("text", "");
        part.set("annotations", Value::Array(Vec::new()));
        let mut cp = Obj::new();
        cp.set_str("type", "response.content_part.added");
        cp.set_str("item_id", &self.msg_id);
        cp.set_num("output_index", idx as i64);
        cp.set_num("content_index", 0);
        cp.set("part", part.build());
        sse_data(sink, &cp.build());
    }

    fn finish_items(&mut self, sink: &mut dyn ClientSink) {
        if let Some(idx) = self.msg_out_idx.take() {
            let mut part = Obj::new();
            part.set_str("type", "output_text");
            part.set_str("text", &self.msg_text);
            part.set("annotations", Value::Array(Vec::new()));
            let part_value = part.build();

            let mut done = Obj::new();
            done.set_str("type", "response.output_text.done");
            done.set_str("item_id", &self.msg_id);
            done.set_num("output_index", idx as i64);
            done.set_num("content_index", 0);
            done.set("part", part_value.clone());
            sse_data(sink, &done.build());

            let mut cpd = Obj::new();
            cpd.set_str("type", "response.content_part.done");
            cpd.set_str("item_id", &self.msg_id);
            cpd.set_num("output_index", idx as i64);
            cpd.set_num("content_index", 0);
            cpd.set("part", part_value.clone());
            sse_data(sink, &cpd.build());

            let mut item = Obj::new();
            item.set_str("id", &self.msg_id);
            item.set_str("type", "message");
            item.set_str("status", "completed");
            item.set_str("role", "assistant");
            item.set(
                "content",
                if self.msg_text.is_empty() { Value::Array(Vec::new()) } else { Value::Array(vec![part_value]) },
            );
            let item_value = item.build();

            let mut oid = Obj::new();
            oid.set_str("type", "response.output_item.done");
            oid.set_num("output_index", idx as i64);
            oid.set("item", item_value.clone());
            sse_data(sink, &oid.build());
            self.output.push(item_value);
        }

        if let Some(reasoning) = self.reasoning.take() {
            let mut part = Obj::new();
            part.set_str("type", "summary_text");
            part.set_str("text", &reasoning.text);
            let mut done = Obj::new();
            done.set_str("type", "response.reasoning_summary_text.done");
            done.set_str("item_id", &reasoning.id);
            done.set_num("output_index", reasoning.out_idx as i64);
            done.set("part", part.build());
            sse_data(sink, &done.build());

            let mut item = Obj::new();
            item.set_str("id", &reasoning.id);
            item.set_str("type", "reasoning");
            item.set_str("status", "completed");
            item.set(
                "summary",
                if reasoning.text.is_empty() { Value::Array(Vec::new()) } else { Value::Array(vec![part.build()]) },
            );
            let item_value = item.build();
            let mut oid = Obj::new();
            oid.set_str("type", "response.output_item.done");
            oid.set_num("output_index", reasoning.out_idx as i64);
            oid.set("item", item_value.clone());
            sse_data(sink, &oid.build());
            self.output.push(item_value);
        }

        if let Some(tool) = self.tool.take() {
            let mut item = Obj::new();
            item.set_str("id", &tool.id);
            item.set_str("type", "function_call");
            item.set_str("status", "completed");
            item.set_str("call_id", &tool.call_id);
            item.set_str("name", &tool.name);
            item.set_str("arguments", &tool.args);
            let item_value = item.build();
            let mut oid = Obj::new();
            oid.set_str("type", "response.output_item.done");
            oid.set_num("output_index", tool.out_idx as i64);
            oid.set("item", item_value.clone());
            sse_data(sink, &oid.build());
            self.output.push(item_value);
        }
    }

    pub fn on_event(&mut self, ev: &Event, sink: &mut dyn ClientSink) {
        if self.ended {
            return;
        }
        match ev {
            Event::Text(t) => {
                self.ensure_start(sink);
                self.ensure_msg(sink);
                self.msg_text.push_str(t);
                let mut out = Obj::new();
                out.set_str("type", "response.output_text.delta");
                out.set_str("item_id", &self.msg_id);
                out.set_num("output_index", self.msg_out_idx.unwrap_or(0) as i64);
                out.set_num("content_index", 0);
                out.set_str("delta", t);
                sse_data(sink, &out.build());
            }
            Event::Reasoning(t) => {
                self.ensure_start(sink);
                if self.reasoning.is_none() {
                    let idx = self.next_out_idx;
                    self.next_out_idx += 1;
                    let id = rand_id("rs_");
                    let mut item = Obj::new();
                    item.set_str("id", &id);
                    item.set_str("type", "reasoning");
                    item.set_str("status", "in_progress");
                    item.set("summary", Value::Array(Vec::new()));
                    let mut added = Obj::new();
                    added.set_str("type", "response.output_item.added");
                    added.set_num("output_index", idx as i64);
                    added.set("item", item.build());
                    sse_data(sink, &added.build());
                    self.reasoning = Some(ResponsesReasoning { id, out_idx: idx, text: String::new() });
                }
                if let Some(r) = self.reasoning.as_mut() {
                    r.text.push_str(t);
                    let mut out = Obj::new();
                    out.set_str("type", "response.reasoning_summary_text.delta");
                    out.set_str("item_id", &r.id);
                    out.set_num("output_index", r.out_idx as i64);
                    out.set_str("delta", t);
                    sse_data(sink, &out.build());
                }
            }
            Event::ToolStart { index: _, id, name } => {
                self.ensure_start(sink);
                let idx = self.next_out_idx;
                self.next_out_idx += 1;
                let tool = ResponsesTool {
                    id: rand_id("fc_"),
                    call_id: if id.is_empty() { rand_id("call_") } else { id.clone() },
                    name: name.clone(),
                    out_idx: idx,
                    args: String::new(),
                };
                let mut item = Obj::new();
                item.set_str("id", &tool.id);
                item.set_str("type", "function_call");
                item.set_str("status", "in_progress");
                item.set_str("call_id", &tool.call_id);
                item.set_str("name", &tool.name);
                item.set_str("arguments", "");
                let mut added = Obj::new();
                added.set_str("type", "response.output_item.added");
                added.set_num("output_index", idx as i64);
                added.set("item", item.build());
                sse_data(sink, &added.build());
                self.tool = Some(tool);
            }
            Event::ToolDelta { index: _, json } => {
                if let Some(tool) = self.tool.as_mut() {
                    tool.args.push_str(json);
                    let mut out = Obj::new();
                    out.set_str("type", "response.function_call_arguments.delta");
                    out.set_str("item_id", &tool.id);
                    out.set_num("output_index", tool.out_idx as i64);
                    out.set_str("delta", json);
                    sse_data(sink, &out.build());
                }
            }
            Event::End { finish, usage } => {
                self.ended = true;
                self.ensure_start(sink);
                self.finish_items(sink);
                self.usage = *usage;
                let status = match finish {
                    FinishReason::Length => "incomplete",
                    FinishReason::ContentFilter => "failed",
                    _ => "completed",
                };
                let mut full = self.base_response(status);
                if let Value::Object(map) = &mut full {
                    map.insert("output".to_string(), Value::Array(self.output.clone()));
                    if status == "incomplete" {
                        map.insert(
                            "incomplete_details".to_string(),
                            Obj::new().set_str("reason", "max_output_tokens").build(),
                        );
                    }
                    map.insert("usage".to_string(), responses_usage(usage));
                    if status == "failed" {
                        map.insert(
                            "error".to_string(),
                            Obj::new()
                                .set_str("code", "server_error")
                                .set_str("message", "upstream finished with content_filter")
                                .build(),
                        );
                    }
                }
                sse_data(
                    sink,
                    &Obj::new().set_str("type", &format!("response.{status}")).set("response", full).build(),
                );
                sink.write("data: [DONE]\n\n");
                sink.end();
            }
            Event::Start { .. } => {}
        }
    }
}

/// Convenience for tests: run a whole event list through a writer and return the bytes.
pub fn render(dialect: Dialect, model: &str, gemini_array: bool, events: &[Event]) -> String {
    let mut sink = StringSink::default();
    let mut writer = ClientWriter::new(dialect, model, gemini_array);
    for ev in events {
        writer.on_event(ev, &mut sink);
    }
    sink.body
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::FinishReason;

    fn events() -> Vec<Event> {
        vec![
            Event::Text("Hel".to_string()),
            Event::Text("lo".to_string()),
            Event::End { finish: FinishReason::Stop, usage: Usage { input: 3, output: 2, ..Usage::default() } },
        ]
    }

    #[test]
    fn openai_writer_emits_role_first_and_done_last() {
        let body = render(Dialect::OpenAi, "m", false, &events());
        assert!(body.contains("\"role\":\"assistant\""));
        assert!(body.trim_end().ends_with("data: [DONE]"));
        assert_eq!(body.matches("data: ").count(), 6);
    }

    #[test]
    fn claude_writer_opens_and_closes_each_block() {
        let body = render(Dialect::Claude, "m", false, &events());
        assert!(body.contains("event: message_start"));
        assert!(body.contains("event: content_block_start"));
        assert!(body.contains("event: content_block_stop"));
        assert!(body.contains("event: message_stop"));
    }

    #[test]
    fn gemini_array_mode_is_a_json_array() {
        let body = render(Dialect::Gemini, "m", true, &events());
        assert!(body.starts_with('['));
        assert!(body.trim_end().ends_with(']'));
    }

    #[test]
    fn empty_stream_still_closes_the_message() {
        let body =
            render(Dialect::Claude, "m", false, &[Event::End { finish: FinishReason::Stop, usage: Usage::default() }]);
        assert!(body.contains("message_stop"));
    }
}
