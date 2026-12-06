//! Server-Sent Events framing, ported from `../sse.js`.
//!
//! The Node parser exists because the naive "split on \n, keep data: lines, flush on blank
//! line" decoder loses events in the real world: a last event without a trailing newline,
//! bare CR, CRLF split across packets, a BOM before the first field, or an upstream that
//! omits the blank line between events. This port keeps those tolerances.
//!
//! Difference that is deliberate: Node decoded each chunk with a `StringDecoder` because
//! `Buffer#toString` per chunk splits UTF-8 code points. Here the parser works on bytes and
//! only decodes a *complete line*, which cannot split a code point, so the same class of bug
//! is gone by construction. The 8 MB line cap is measured in bytes rather than UTF-16 units.

/// A single SSE line has no business being this long; past it the fragment is dropped and the
/// parser starts over, so an upstream that never sends a newline cannot grow memory forever.
pub const MAX_SSE_LINE: usize = 8 * 1024 * 1024;

const LF: u8 = b'\n';
const CR: u8 = b'\r';
const COLON: u8 = b':';

/// One dispatched SSE event.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data_lines: Vec<String>,
    pub id: Option<String>,
    pub retry: Option<u64>,
    /// The field lines exactly as they arrived, each terminated by `\n`, plus the blank line.
    pub raw: String,
}

impl SseEvent {
    /// `data` as the SSE spec defines it: the `data:` values joined by a newline.
    pub fn data(&self) -> String {
        self.data_lines.join("\n")
    }

    pub fn is_done(&self) -> bool {
        self.data().trim() == "[DONE]"
    }
}

#[derive(Debug, Default)]
pub struct SseParser {
    started: bool,
    ended: bool,
    line: Vec<u8>,
    /// Inside a line whose head was already dropped for exceeding the cap.
    dropping: bool,
    /// Last byte was CR: the next byte decides whether it was CRLF or a bare CR.
    pending_cr: bool,
    field_lines: Vec<String>,
    data_lines: Vec<String>,
    event_name: String,
    event_id: Option<String>,
    retry: Option<u64>,
    has_fields: bool,
    dropped_bytes: u64,
}

impl SseParser {
    pub fn new() -> Self {
        SseParser::default()
    }

    /// Total bytes discarded by the runaway-line guard (surfaced in logs).
    pub fn dropped_bytes(&self) -> u64 {
        self.dropped_bytes
    }

    pub fn push<F: FnMut(SseEvent)>(&mut self, chunk: &[u8], on_event: &mut F) {
        if self.ended || chunk.is_empty() {
            return;
        }
        let mut data = chunk;
        if !self.started {
            self.started = true;
            // UTF-8 BOM before the first field.
            if data.starts_with(&[0xEF, 0xBB, 0xBF]) {
                data = &data[3..];
            }
        }
        self.feed(data, on_event);
    }

    /// End of stream: flush a trailing CR, a trailing partial line, and whatever is pending.
    pub fn end<F: FnMut(SseEvent)>(&mut self, on_event: &mut F) {
        if self.ended {
            return;
        }
        self.ended = true;
        if self.pending_cr {
            self.pending_cr = false;
            self.emit_line(on_event);
        }
        if !self.line.is_empty() {
            self.emit_line(on_event);
        }
        self.dispatch(on_event);
    }

    fn feed<F: FnMut(SseEvent)>(&mut self, data: &[u8], on_event: &mut F) {
        let mut i = 0;
        if self.pending_cr {
            self.pending_cr = false;
            if data[0] == LF {
                i = 1;
            }
            self.emit_line(on_event);
        }
        while i < data.len() {
            let b = data[i];
            if self.dropping {
                // Swallow the rest of a runaway line up to and including its terminator.
                if b == LF || b == CR {
                    self.dropping = false;
                    // A CR at the very edge is still pending: the next byte may be its LF.
                    if b == CR && i + 1 == data.len() {
                        self.pending_cr = true;
                    }
                }
                i += 1;
                continue;
            }
            if b == LF {
                self.emit_line(on_event);
                i += 1;
            } else if b == CR {
                if i + 1 < data.len() {
                    self.emit_line(on_event);
                    i += if data[i + 1] == LF { 2 } else { 1 };
                } else {
                    self.pending_cr = true;
                    i += 1;
                }
            } else {
                self.line.push(b);
                if self.line.len() > MAX_SSE_LINE {
                    self.drop_runaway_line();
                }
                i += 1;
            }
        }
    }

    fn drop_runaway_line(&mut self) {
        self.dropping = true;
        self.dropped_bytes += self.line.len() as u64;
        self.reset_event_state();
        self.line.clear();
    }

    fn reset_event_state(&mut self) {
        self.field_lines.clear();
        self.data_lines.clear();
        self.event_name.clear();
        self.event_id = None;
        self.retry = None;
        self.has_fields = false;
    }

    fn emit_line<F: FnMut(SseEvent)>(&mut self, on_event: &mut F) {
        let line = std::mem::take(&mut self.line);
        if line.len() > MAX_SSE_LINE {
            self.dropped_bytes += line.len() as u64;
            self.reset_event_state();
            return;
        }
        if line.is_empty() {
            self.dispatch(on_event);
            return;
        }
        if line[0] == COLON {
            // Comment (used as a keep-alive): preserved in `raw` for passthrough callers only.
            return;
        }
        let text = String::from_utf8_lossy(&line).into_owned();
        let (field, mut value) = match text.find(':') {
            Some(at) => (text[..at].to_string(), text[at + 1..].to_string()),
            None => (text.clone(), String::new()),
        };
        if value.starts_with(' ') {
            value.remove(0);
        }
        match field.as_str() {
            "data" => {
                self.data_lines.push(value);
                self.field_lines.push(text);
                self.has_fields = true;
            }
            "event" => {
                self.event_name = value;
                self.field_lines.push(text);
                self.has_fields = true;
            }
            "id" => {
                if !value.contains('\u{0}') {
                    self.event_id = Some(value);
                }
                self.field_lines.push(text);
                self.has_fields = true;
            }
            "retry" => {
                if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
                    self.retry = value.parse::<u64>().ok();
                }
                self.field_lines.push(text);
                self.has_fields = true;
            }
            _ => {}
        }
    }

    fn dispatch<F: FnMut(SseEvent)>(&mut self, on_event: &mut F) {
        if !self.has_fields && self.data_lines.is_empty() {
            return;
        }
        let mut raw = String::new();
        if self.has_fields {
            for l in &self.field_lines {
                raw.push_str(l);
                raw.push('\n');
            }
            raw.push('\n');
        }
        let ev = SseEvent {
            event: if self.event_name.is_empty() { None } else { Some(self.event_name.clone()) },
            data_lines: std::mem::take(&mut self.data_lines),
            id: self.event_id.clone(),
            retry: self.retry,
            raw,
        };
        self.reset_event_state();
        on_event(ev);
    }
}

/// `jsonish` from `../sse.js`: is this payload a JSON document (or the `[DONE]` sentinel)?
pub fn jsonish(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() {
        return false;
    }
    if t == "[DONE]" {
        return true;
    }
    if !matches!(t.as_bytes()[0], b'{' | b'[') {
        return false;
    }
    serde_json::from_str::<serde_json::Value>(t).is_ok()
}

/// `SSEDecoder` semantics: one event may carry several payloads.
///
/// A sloppy upstream that omits the blank line makes several JSON documents land in one
/// `data:` field set; when every line is itself JSON, each line is a separate payload.
pub fn decode_data_lines(ev: &SseEvent) -> Vec<String> {
    if ev.data_lines.is_empty() {
        return Vec::new();
    }
    if ev.data_lines.len() == 1 {
        return vec![ev.data_lines[0].clone()];
    }
    let joined = ev.data_lines.join("\n");
    if jsonish(&joined) {
        return vec![joined];
    }
    let all_json = ev.data_lines.iter().filter(|l| !l.trim().is_empty()).all(|l| jsonish(l));
    if all_json {
        return ev.data_lines.clone();
    }
    vec![joined]
}

/// Convenience iterator-style helper for callers that already hold a whole body.
pub fn parse_all(body: &[u8]) -> Vec<SseEvent> {
    let mut parser = SseParser::new();
    let mut out = Vec::new();
    parser.push(body, &mut |ev| out.push(ev));
    parser.end(&mut |ev| out.push(ev));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn events(chunks: &[&str]) -> Vec<SseEvent> {
        let mut p = SseParser::new();
        let mut out = Vec::new();
        for c in chunks {
            p.push(c.as_bytes(), &mut |ev| out.push(ev));
        }
        p.end(&mut |ev| out.push(ev));
        out
    }

    #[test]
    fn splits_lf_and_joins_multiple_data_lines() {
        let evs = events(&["data: a\ndata: b\n\n"]);
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].data(), "a\nb");
        assert_eq!(evs[0].raw, "data: a\ndata: b\n\n");
    }

    #[test]
    fn last_event_without_trailing_blank_line_is_flushed() {
        let evs = events(&["data: {\"x\":1}"]);
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].data(), "{\"x\":1}");
    }

    #[test]
    fn crlf_split_across_chunks() {
        let evs = events(&["data: a\r", "\ndata: b\r\n\r\n"]);
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].data_lines, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn bare_cr_terminates_lines() {
        let evs = events(&["data: x\revent: y\r\r"]);
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].event.as_deref(), Some("y"));
        assert_eq!(evs[0].data(), "x");
    }

    #[test]
    fn bom_is_stripped() {
        let evs = events(&["\u{feff}data: a\n\n"]);
        assert_eq!(evs[0].data(), "a");
    }

    #[test]
    fn comment_lines_are_not_field_lines() {
        let evs = events(&[": keep-alive\n\ndata: a\n\n"]);
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].data(), "a");
        assert!(evs[0].raw.starts_with("data: a"));
    }

    #[test]
    fn back_to_back_json_events_are_split() {
        let mut p = SseParser::new();
        let mut out = Vec::new();
        p.push(b"data: {\"a\":1}\ndata: {\"b\":2}\n\n", &mut |ev| out.push(ev));
        p.end(&mut |ev| out.push(ev));
        assert_eq!(decode_data_lines(&out[0]), vec!["{\"a\":1}".to_string(), "{\"b\":2}".to_string()]);
    }

    #[test]
    fn runaway_line_is_dropped_and_stream_recovers() {
        let mut p = SseParser::new();
        let mut out = Vec::new();
        let huge = vec![b'x'; MAX_SSE_LINE + 8];
        p.push(&huge, &mut |ev| out.push(ev));
        p.push(b"\n\ndata: back\n\n", &mut |ev| out.push(ev));
        p.end(&mut |ev| out.push(ev));
        assert!(p.dropped_bytes() > 0);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].data(), "back");
    }

    #[test]
    fn retry_only_accepts_digits() {
        let evs = events(&["retry: 12\ndata: x\n\n", "retry: 1x\ndata: y\n\n"]);
        assert_eq!(evs[0].retry, Some(12));
        assert_eq!(evs[1].retry, None);
    }
}
