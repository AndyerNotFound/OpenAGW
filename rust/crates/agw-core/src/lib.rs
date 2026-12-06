//! `agw-core` — the I/O-free heart of the Rust OpenAGW.
//!
//! Everything here is a pure function over JSON values and bytes: the canonical
//! request/response IR, the four dialect converters (OpenAI Chat Completions,
//! Claude Messages, Gemini generateContent, OpenAI Responses), the SSE parser and
//! the streaming event codec. The gateway crate wires these to sockets; the
//! conformance tests wire them to fixtures produced by the Node implementation.
//!
//! Design rule: **behaviour is defined by `../convert.js` and `../sse.js`**, not by
//! what would feel idiomatic. Where the Node code relies on `undefined` versus
//! `null`, this crate keeps the same distinction (`Option<Value>` where `Some(Null)`
//! is a real, transmitted null).

pub mod dialect;
pub mod ir;
pub mod sse;
pub mod stream;
pub mod util;
pub mod writer;

pub use ir::{Dialect, Event, FinishReason, Message, Request, Response, Role, ToolCall, Usage};
pub use sse::{decode_data_lines, SseEvent, SseParser, MAX_SSE_LINE};
pub use writer::{ClientSink, StringSink};
