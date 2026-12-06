//! Differential conformance tests against the Node implementation.
//!
//! `rust/fixtures/conformance.json` is produced by `node rust/tools/gen-fixtures.js`, which runs
//! the real `convert.js` / `sse.js`. Every assertion here replays the same input through the Rust
//! converter and demands the same output. Random ids and `created` stamps are normalised on both
//! sides before comparing; everything else has to match exactly.

use serde_json::{Map, Value};

use agw_core::dialect::{self, BuildOptions};
use agw_core::ir::{Dialect, Event, FinishReason, Response, Usage};
use agw_core::stream::StreamParser;
use agw_core::writer::{render, ClientWriter, StringSink};

fn fixtures() -> Value {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/conformance.json");
    let raw =
        std::fs::read_to_string(path).expect("fixtures/conformance.json missing; run node rust/tools/gen-fixtures.js");
    serde_json::from_str(&raw).expect("fixtures are not valid JSON")
}

fn dialect_of(name: &str) -> Dialect {
    match name {
        "openai" => Dialect::OpenAi,
        "claude" => Dialect::Claude,
        "gemini" => Dialect::Gemini,
        "responses" => Dialect::Responses,
        other => panic!("unknown dialect {other}"),
    }
}

// ------------------------------------------------------------------ normalisation

const ID_PREFIXES: [&str; 7] = ["chatcmpl-", "msg_", "resp_", "rs_", "fc_", "toolu_", "call_"];

fn is_hex(b: u8) -> bool {
    b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
}

/// Replace ids and timestamps so a random id does not fail an otherwise identical result.
pub fn normalize_text(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    'outer: while i < bytes.len() {
        for prefix in ID_PREFIXES {
            if bytes[i..].starts_with(prefix.as_bytes()) {
                let start = i + prefix.len();
                let mut end = start;
                while end < bytes.len() && is_hex(bytes[end]) {
                    end += 1;
                }
                if end - start >= 10 {
                    out.push_str(prefix);
                    out.push_str("<id>");
                    i = end;
                    continue 'outer;
                }
            }
        }
        if bytes[i..].starts_with(b"\"created\"") || bytes[i..].starts_with(b"\"created_at\"") {
            let key = if bytes[i..].starts_with(b"\"created_at\"") { "\"created_at\"" } else { "\"created\"" };
            let mut j = i + key.len();
            if j < bytes.len() && bytes[j] == b':' {
                j += 1;
                let digits_start = j;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    j += 1;
                }
                if j > digits_start {
                    out.push_str(key);
                    out.push_str(":0");
                    i = j;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn normalize_json(v: &Value) -> Value {
    match v {
        Value::String(s) => Value::String(normalize_text(s)),
        Value::Array(items) => Value::Array(items.iter().map(normalize_json).collect()),
        Value::Object(obj) => {
            let mut out = Map::new();
            for (k, val) in obj {
                if (k == "created" || k == "created_at") && val.is_number() {
                    out.insert(k.clone(), Value::from(0));
                } else {
                    out.insert(k.clone(), normalize_json(val));
                }
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn assert_same(case: &str, actual: &Value, expected: &Value) {
    let a = normalize_json(actual);
    let b = normalize_json(expected);
    if a != b {
        panic!(
            "case `{case}` differs\n--- rust ---\n{}\n--- node ---\n{}",
            serde_json::to_string_pretty(&a).unwrap(),
            serde_json::to_string_pretty(&b).unwrap()
        );
    }
}

fn assert_same_text(case: &str, actual: &str, expected: &str) {
    let a = normalize_text(actual);
    let b = normalize_text(expected);
    if a != b {
        panic!("stream `{case}` differs\n--- rust ---\n{:?}\n--- node ---\n{:?}", a, b);
    }
}

// ------------------------------------------------------------------ requests

#[test]
fn request_parsing_matches_node() {
    let f = fixtures();
    let cases = f["requests"].as_array().expect("requests[]");
    assert!(!cases.is_empty());
    for c in cases {
        let name = c["name"].as_str().unwrap();
        let dialect = dialect_of(c["dialect"].as_str().unwrap());
        let url_model = c["urlModel"].as_str();
        let req = dialect::parse_request(&c["body"], dialect, url_model);
        assert_same(&format!("{name}/canonical"), &req.to_value(), &c["canonical"]);
    }
}

#[test]
fn request_building_matches_node() {
    let f = fixtures();
    for c in f["requests"].as_array().unwrap() {
        let name = c["name"].as_str().unwrap();
        let dialect = dialect_of(c["dialect"].as_str().unwrap());
        let url_model = c["urlModel"].as_str();
        let req = dialect::parse_request(&c["body"], dialect, url_model);
        for b in c["builds"].as_array().unwrap() {
            let target = dialect_of(b["dialect"].as_str().unwrap());
            let body = dialect::build_upstream_body(&req, target, BuildOptions::default());
            assert_same(&format!("{name}/build/{}", b["dialect"].as_str().unwrap()), &body, &b["body"]);
        }
    }
}

// ------------------------------------------------------------------ responses

#[test]
fn response_parsing_matches_node() {
    let f = fixtures();
    for c in f["responses"].as_array().unwrap() {
        let name = c["name"].as_str().unwrap();
        let dialect = dialect_of(c["dialect"].as_str().unwrap());
        let parsed = dialect::parse_response(&c["body"], dialect);
        assert_same(&format!("{name}/canonical"), &parsed.to_value(), &c["canonical"]);
    }
}

#[test]
fn response_building_matches_node() {
    let f = fixtures();
    for c in f["responses"].as_array().unwrap() {
        let name = c["name"].as_str().unwrap();
        let source = dialect_of(c["dialect"].as_str().unwrap());
        let parsed = dialect::parse_response(&c["body"], source);
        for t in c["targets"].as_array().unwrap() {
            let target = dialect_of(t["dialect"].as_str().unwrap());
            let model = t["model"].as_str().unwrap();
            let body = dialect::build_client_response(&parsed, target, model);
            assert_same(&format!("{name}/emit/{}", t["dialect"].as_str().unwrap()), &body, &t["body"]);
        }
    }
}

// ------------------------------------------------------------------ streams

fn response_from_value(v: &Value) -> Response {
    let usage = &v["usage"];
    let finish = match v["finish_reason"].as_str().unwrap() {
        "stop" => FinishReason::Stop,
        "length" => FinishReason::Length,
        "tool_calls" => FinishReason::ToolCalls,
        _ => FinishReason::ContentFilter,
    };
    Response {
        text: v["text"].as_str().unwrap_or("").to_string(),
        reasoning: v["reasoning"].as_str().map(str::to_string),
        tool_calls: Vec::new(),
        finish,
        usage: Usage {
            input: usage["input"].as_u64().unwrap_or(0),
            output: usage["output"].as_u64().unwrap_or(0),
            cached: usage["cached"].as_u64().unwrap_or(0),
            cache_read: usage["cacheRead"].as_u64(),
            cache_write: usage["cacheWrite"].as_u64(),
            reasoning: usage["reasoning"].as_u64().unwrap_or(0),
        },
    }
}

#[test]
fn streaming_matches_node() {
    let f = fixtures();
    for c in f["streams"].as_array().unwrap() {
        let name = c["name"].as_str().unwrap();
        let upstream = dialect_of(c["dialect"].as_str().unwrap());
        for t in c["targets"].as_array().unwrap() {
            let client = dialect_of(t["dialect"].as_str().unwrap());
            let array_mode = t["geminiArray"].as_bool().unwrap_or(false);

            let mut parser = StreamParser::new(upstream);
            let mut sink = StringSink::default();
            let mut writer = ClientWriter::new(client, "served-model", array_mode);
            for frame in c["frames"].as_array().unwrap() {
                for ev in parser.handle(frame) {
                    writer.on_event(&ev, &mut sink);
                }
            }
            for ev in parser.finish() {
                writer.on_event(&ev, &mut sink);
            }
            assert_same_text(
                &format!("{name}/{}", t["dialect"].as_str().unwrap()),
                &sink.body,
                t["sse"].as_str().unwrap(),
            );
        }
    }
}

// A canonical response with tool calls is rebuilt from the node fixture, which keeps the tool
// array intact: the stream writers above never need it, the JSON writers below do.
#[test]
fn response_with_tool_calls_round_trips() {
    let f = fixtures();
    let c = &f["responses"][0];
    let mut resp = response_from_value(&c["canonical"]);
    resp.tool_calls = c["canonical"]["tool_calls"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tc| agw_core::ir::ToolCall {
            id: tc["id"].as_str().map(str::to_string),
            name: tc["function"]["name"].as_str().unwrap_or("").to_string(),
            arguments: tc["function"]["arguments"].as_str().unwrap_or("{}").to_string(),
        })
        .collect();
    let body = dialect::build_client_response(&resp, Dialect::OpenAi, "m");
    assert_eq!(body["choices"][0]["message"]["tool_calls"][0]["function"]["name"], "f");
}

#[test]
fn events_round_trip_through_isolation() {
    // Guards against a writer silently swallowing an event class.
    let evs = vec![
        Event::Text("a".into()),
        Event::Reasoning("r".into()),
        Event::ToolStart { index: 0, id: "call_1".into(), name: "f".into() },
        Event::ToolDelta { index: 0, json: "{}".into() },
        Event::End { finish: FinishReason::Stop, usage: Usage::default() },
    ];
    let sse = render(Dialect::Responses, "m", false, &evs);
    assert!(sse.contains("response.output_text.delta"));
    assert!(sse.contains("response.reasoning_summary_text.delta"));
    assert!(sse.contains("response.function_call_arguments.delta"));
}
