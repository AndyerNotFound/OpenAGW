//! Upstream streaming JSON → canonical events (`UpstreamStreamParser` /
//! `ResponsesStreamParser` in `../convert.js`).
//!
//! The parser is fed one already-parsed JSON object per SSE data payload. It keeps the
//! cross-event state each dialect needs: the tool-call cursor (OpenAI/Claude number their
//! tool deltas, Gemini does not), and the usage/finish pair that only arrives at the end.

use serde_json::Value;

use crate::ir::{Dialect, Event, FinishReason, Usage};
use crate::util::{js_string, rand_id};

#[derive(Debug)]
pub struct StreamParser {
    dialect: Dialect,
    finished: bool,
    finish_reason: Option<FinishReason>,
    usage: Option<Usage>,
    tool_idx: usize,
}

impl StreamParser {
    pub fn new(dialect: Dialect) -> Self {
        StreamParser { dialect, finished: false, finish_reason: None, usage: None, tool_idx: 0 }
    }

    pub fn finish_reason(&self) -> Option<FinishReason> {
        self.finish_reason
    }

    pub fn usage(&self) -> Option<Usage> {
        self.usage
    }

    pub fn handle(&mut self, j: &Value) -> Vec<Event> {
        match self.dialect {
            Dialect::OpenAi => self.handle_openai(j),
            Dialect::Claude => self.handle_claude(j),
            Dialect::Gemini => self.handle_gemini(j),
            Dialect::Responses => self.handle_responses(j),
        }
    }

    /// Always emits exactly one `end` event, even if the upstream never said anything.
    pub fn finish(&mut self) -> Vec<Event> {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;
        let usage = self.usage.unwrap_or_default();
        vec![Event::End { finish: self.finish_reason.unwrap_or(FinishReason::Stop), usage }]
    }

    fn handle_openai(&mut self, j: &Value) -> Vec<Event> {
        let mut evs = Vec::new();
        let choice = j.get("choices").and_then(Value::as_array).and_then(|a| a.first());
        let delta = choice.and_then(|c| c.get("delta"));

        if let Some(d) = delta {
            if let Some(content) = d.get("content").and_then(Value::as_str) {
                if !content.is_empty() {
                    evs.push(Event::Text(content.to_string()));
                }
            }
            if let Some(reasoning) = d.get("reasoning_content").and_then(Value::as_str) {
                if !reasoning.is_empty() {
                    evs.push(Event::Reasoning(reasoning.to_string()));
                }
            }
            if let Some(calls) = d.get("tool_calls").and_then(Value::as_array) {
                for tc in calls {
                    let index = tc.get("index").and_then(Value::as_u64).map(|i| i as usize).unwrap_or(self.tool_idx);
                    let function = tc.get("function");
                    let name = function.and_then(|f| f.get("name")).and_then(Value::as_str).unwrap_or("");
                    let id = tc.get("id").and_then(Value::as_str);
                    if id.is_some() || !name.is_empty() {
                        evs.push(Event::ToolStart {
                            index,
                            id: id.map(str::to_string).unwrap_or_else(|| format!("call_{name}")),
                            name: name.to_string(),
                        });
                    }
                    if let Some(args) = function.and_then(|f| f.get("arguments")).and_then(Value::as_str) {
                        if !args.is_empty() {
                            evs.push(Event::ToolDelta { index, json: args.to_string() });
                        }
                    }
                    if let Some(i) = tc.get("index").and_then(Value::as_u64) {
                        if i as usize >= self.tool_idx {
                            self.tool_idx = i as usize + 1;
                        }
                    }
                }
            }
        }

        if let Some(u) = j.get("usage").filter(|v| v.is_object()) {
            let cached = u
                .get("prompt_tokens_details")
                .and_then(|d| d.get("cached_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            self.usage = Some(Usage {
                input: u.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0),
                output: u.get("completion_tokens").and_then(Value::as_u64).unwrap_or(0),
                cached,
                cache_read: Some(cached),
                cache_write: None,
                reasoning: u
                    .get("completion_tokens_details")
                    .and_then(|d| d.get("reasoning_tokens"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
            });
        }

        if let Some(fr) = choice.and_then(|c| c.get("finish_reason")).and_then(Value::as_str) {
            self.finish_reason = FinishReason::from_openai(fr);
        }
        evs
    }

    fn handle_claude(&mut self, j: &Value) -> Vec<Event> {
        let mut evs = Vec::new();
        match j.get("type").and_then(Value::as_str).unwrap_or("") {
            "message_start" => {
                let u = j.get("message").and_then(|m| m.get("usage")).cloned().unwrap_or(Value::Null);
                let read = u.get("cache_read_input_tokens").and_then(Value::as_u64).unwrap_or(0);
                let write = u.get("cache_creation_input_tokens").and_then(Value::as_u64).unwrap_or(0);
                let input = u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
                let previous_output = self.usage.map(|u| u.output).unwrap_or(0);
                self.usage = Some(Usage {
                    input,
                    output: previous_output,
                    cached: read + write,
                    cache_read: Some(read),
                    cache_write: Some(write),
                    reasoning: 0,
                });
                evs.push(Event::Start { input, cached: read + write });
            }
            "content_block_start" => {
                let b = j.get("content_block").cloned().unwrap_or(Value::Null);
                if b.get("type").and_then(Value::as_str) == Some("tool_use") {
                    let index = self.tool_idx;
                    self.tool_idx += 1;
                    evs.push(Event::ToolStart {
                        index,
                        id: b.get("id").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| rand_id("toolu_")),
                        name: b.get("name").and_then(Value::as_str).unwrap_or("").to_string(),
                    });
                }
            }
            "content_block_delta" => {
                let d = j.get("delta").cloned().unwrap_or(Value::Null);
                match d.get("type").and_then(Value::as_str).unwrap_or("") {
                    "text_delta" => {
                        if let Some(t) = d.get("text").and_then(Value::as_str) {
                            if !t.is_empty() {
                                evs.push(Event::Text(t.to_string()));
                            }
                        }
                    }
                    "thinking_delta" => {
                        if let Some(t) = d.get("thinking").and_then(Value::as_str) {
                            if !t.is_empty() {
                                evs.push(Event::Reasoning(t.to_string()));
                            }
                        }
                    }
                    "input_json_delta" => {
                        if let Some(partial) = d.get("partial_json").and_then(Value::as_str) {
                            if !partial.is_empty() {
                                evs.push(Event::ToolDelta {
                                    index: self.tool_idx.saturating_sub(1),
                                    json: partial.to_string(),
                                });
                            }
                        }
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                let d = j.get("delta").cloned().unwrap_or(Value::Null);
                if let Some(sr) = d.get("stop_reason").and_then(Value::as_str) {
                    self.finish_reason = FinishReason::from_claude(sr);
                }
                if let Some(u) = j.get("usage").filter(|v| v.is_object()) {
                    if let Some(output) = u.get("output_tokens").and_then(Value::as_u64) {
                        let prev = self.usage;
                        let cached_fallback = u
                            .get("cache_read_input_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(0)
                            + u.get("cache_creation_input_tokens").and_then(Value::as_u64).unwrap_or(0);
                        self.usage = Some(Usage {
                            input: prev.map(|p| p.input).unwrap_or(0),
                            output,
                            cached: prev.map(|p| p.cached).filter(|c| *c > 0).unwrap_or(cached_fallback),
                            cache_read: prev.and_then(|p| p.cache_read),
                            cache_write: prev.and_then(|p| p.cache_write),
                            reasoning: u
                                .get("reasoning_tokens")
                                .and_then(Value::as_u64)
                                .or_else(|| prev.map(|p| p.reasoning))
                                .unwrap_or(0),
                        });
                    }
                }
            }
            _ => {}
        }
        evs
    }

    fn handle_gemini(&mut self, j: &Value) -> Vec<Event> {
        let mut evs = Vec::new();
        let cand = j.get("candidates").and_then(Value::as_array).and_then(|a| a.first());

        if let Some(parts) = cand.and_then(|c| c.get("content")).and_then(|c| c.get("parts")).and_then(Value::as_array) {
            for p in parts {
                if let Some(text) = p.get("text").and_then(Value::as_str) {
                    if p.get("thought").and_then(Value::as_bool).unwrap_or(false) {
                        evs.push(Event::Reasoning(text.to_string()));
                    } else {
                        evs.push(Event::Text(text.to_string()));
                    }
                    continue;
                }
                if let Some(call) = p.get("functionCall").or_else(|| p.get("function_call")) {
                    let index = self.tool_idx;
                    self.tool_idx += 1;
                    let name = call.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                    evs.push(Event::ToolStart { index, id: format!("call_gm_{index}"), name });
                    let args = call.get("args").cloned().unwrap_or(Value::Object(Default::default()));
                    evs.push(Event::ToolDelta { index, json: args.to_string() });
                }
            }
        }

        if let Some(u) = j.get("usageMetadata").or_else(|| j.get("usage_metadata")) {
            let cached = u
                .get("cachedContentTokenCount")
                .or_else(|| u.get("cached_content_token_count"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            self.usage = Some(Usage {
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
            });
        }

        if let Some(fr) = cand
            .and_then(|c| c.get("finishReason").or_else(|| c.get("finish_reason")))
            .and_then(Value::as_str)
        {
            // The streaming path only ever knew these four, unlike the non-stream parser.
            self.finish_reason = FinishReason::from_gemini(fr);
        }
        evs
    }

    fn handle_responses(&mut self, j: &Value) -> Vec<Event> {
        let mut evs = Vec::new();
        match j.get("type").and_then(Value::as_str).unwrap_or("") {
            "response.output_text.delta" => {
                if let Some(delta) = j.get("delta").and_then(Value::as_str) {
                    if !delta.is_empty() {
                        evs.push(Event::Text(delta.to_string()));
                    }
                }
            }
            "response.output_item.added" => {
                let item = j.get("item").cloned().unwrap_or(Value::Null);
                if item.get("type").and_then(Value::as_str) == Some("function_call") {
                    let index = self.tool_idx;
                    self.tool_idx += 1;
                    let id = item
                        .get("id")
                        .or_else(|| item.get("call_id"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("call_{}", item.get("name").and_then(Value::as_str).unwrap_or("")));
                    evs.push(Event::ToolStart {
                        index,
                        id,
                        name: item.get("name").and_then(Value::as_str).unwrap_or("").to_string(),
                    });
                }
            }
            "response.function_call_arguments.delta" => {
                if let Some(delta) = j.get("delta").and_then(Value::as_str) {
                    if !delta.is_empty() {
                        evs.push(Event::ToolDelta {
                            index: self.tool_idx.saturating_sub(1),
                            json: delta.to_string(),
                        });
                    }
                }
            }
            "response.completed" | "response.incomplete" | "response.failed" => {
                let r = j.get("response").cloned().unwrap_or(Value::Null);
                let status = r
                    .get("status")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        j.get("type").and_then(Value::as_str).unwrap_or("completed").replace("response.", "")
                    });
                self.finish_reason = match status.as_str() {
                    "incomplete" => Some(FinishReason::Length),
                    "failed" => Some(FinishReason::ContentFilter),
                    _ => Some(FinishReason::Stop),
                };
                if let Some(u) = r.get("usage").filter(|v| v.is_object()).or_else(|| j.get("usage")) {
                    self.usage = Some(Usage {
                        input: u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0),
                        output: u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0),
                        ..Usage::default()
                    });
                }
            }
            _ => {}
        }
        evs
    }
}

/// Small helper used by the writers: JSON text for a value, matching `JSON.stringify`.
pub fn to_json_text(v: &Value) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "null".to_string())
}

pub fn js_value(v: Option<&Value>) -> String {
    v.map(json_str).unwrap_or_else(|| "null".to_string())
}

fn json_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => js_string(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn kinds(evs: &[Event]) -> Vec<String> {
        evs.iter()
            .map(|e| match e {
                Event::Start { .. } => "start".to_string(),
                Event::Text(_) => "text".to_string(),
                Event::Reasoning(_) => "reasoning".to_string(),
                Event::ToolStart { .. } => "tool_start".to_string(),
                Event::ToolDelta { .. } => "tool_delta".to_string(),
                Event::End { .. } => "end".to_string(),
            })
            .collect()
    }

    #[test]
    fn openai_deltas_become_events() {
        let mut p = StreamParser::new(Dialect::OpenAi);
        let evs = p.handle(&json!({"choices":[{"delta":{"content":"hi"}}]}));
        assert_eq!(kinds(&evs), vec!["text"]);
        let evs = p.handle(&json!({"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":4}}));
        assert!(evs.is_empty());
        let end = p.finish();
        match &end[0] {
            Event::End { finish, usage } => {
                assert_eq!(*finish, FinishReason::Stop);
                assert_eq!(usage.input, 3);
                assert_eq!(usage.output, 4);
            }
            other => panic!("expected end, got {other:?}"),
        }
    }

    #[test]
    fn claude_message_start_reports_usage_then_finish() {
        let mut p = StreamParser::new(Dialect::Claude);
        let evs = p.handle(&json!({"type":"message_start","message":{"usage":{"input_tokens":10,"cache_read_input_tokens":2}}}));
        assert_eq!(kinds(&evs), vec!["start"]);
        p.handle(&json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":7}}));
        match &p.finish()[0] {
            Event::End { finish, usage } => {
                assert_eq!(*finish, FinishReason::Stop);
                assert_eq!(usage.input, 10);
                assert_eq!(usage.output, 7);
                assert_eq!(usage.cached, 2);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn gemini_function_call_becomes_start_plus_delta() {
        let mut p = StreamParser::new(Dialect::Gemini);
        let evs = p.handle(&json!({"candidates":[{"content":{"parts":[{"functionCall":{"name":"f","args":{"a":1}}}]}}]}));
        assert_eq!(kinds(&evs), vec!["tool_start", "tool_delta"]);
    }

    #[test]
    fn finish_is_idempotent() {
        let mut p = StreamParser::new(Dialect::OpenAi);
        assert_eq!(p.finish().len(), 1);
        assert!(p.finish().is_empty());
    }
}
