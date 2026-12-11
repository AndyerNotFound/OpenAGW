//! SSE 解析：`sse.js` 的逐位移植，外加两条不能丢的防线。
//!
//! 旧解码器按 `\n` 切、只留 `data:` 行、空行才 flush，在真实世界里丢过整段事件：
//!
//! * 最后一个事件没有结尾换行；
//! * 上游用裸 CR，或把 CRLF 拆到两个 TCP 包里；
//! * 首个 `data:` 前面带 BOM；
//! * 上游偷懒没在事件之间留空行，几个 JSON 被拼成一串。
//!
//! 这个解析器保留每个事件的**原始字段行**（无损透传），同时接受 LF / CRLF / CR，
//! EOF 时 flush 最后一个事件，且不要求结尾空行。
//!
//! 另外，单行长度有 8 MiB 硬上限：上游如果一直不发换行，`line` 会无限长，
//! 而下游一个字节都收不到 —— 背压永远不会触发，进程就这么被撑死。
//! 超限的残片直接丢弃，并且把同一物理行的剩余部分一起吞掉，
//! 免得丢掉的半截被当成新的字段行转发出去。

/// 单行上限。真实帧远小于这个值（最大的常见情形是内联图片增量）。
pub const MAX_SSE_LINE: usize = 8 * 1024 * 1024;

const BOM: char = '\u{feff}';

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    /// `event:` 字段，没有就是空串。
    pub event: String,
    /// 所有 `data:` 行以 `\n` 连接。
    pub data: String,
    /// 逐行的 data（透传时按原样重发，避免重新拼装引入差异）。
    pub data_lines: Vec<String>,
    pub id: Option<String>,
    pub retry: Option<u64>,
    /// 原始字段行 + 结尾空行。注释行不进来。
    pub raw: String,
}

/// 增量 UTF-8 解码：把一个多字节字符拆到两个 chunk 里也不会吐出替换字符。
#[derive(Debug, Default)]
struct Utf8Decoder {
    pending: Vec<u8>,
}

impl Utf8Decoder {
    fn write(&mut self, chunk: &[u8]) -> String {
        if chunk.is_empty() {
            return String::new();
        }
        let mut buf = std::mem::take(&mut self.pending);
        buf.extend_from_slice(chunk);
        let mut out = String::with_capacity(buf.len());
        let mut i = 0usize;
        while i < buf.len() {
            match std::str::from_utf8(&buf[i..]) {
                Ok(s) => {
                    out.push_str(s);
                    i = buf.len();
                }
                Err(e) => {
                    let valid = e.valid_up_to();
                    if valid > 0 {
                        if let Ok(s) = std::str::from_utf8(&buf[i..i + valid]) {
                            out.push_str(s);
                        }
                        i += valid;
                    }
                    match e.error_len() {
                        Some(n) => {
                            out.push('\u{fffd}');
                            i += n;
                        }
                        None => break,
                    }
                }
            }
        }
        self.pending = buf[i..].to_vec();
        out
    }

    fn finish(&mut self) -> String {
        let tail = std::mem::take(&mut self.pending);
        if tail.is_empty() {
            return String::new();
        }
        String::from_utf8_lossy(&tail).into_owned()
    }
}

#[derive(Debug, Default)]
pub struct SseParser {
    decoder: Utf8Decoder,
    started: bool,
    ended: bool,
    line: String,
    dropping: bool,
    pending_cr: bool,
    field_lines: Vec<String>,
    data_lines: Vec<String>,
    event_name: String,
    event_id: Option<String>,
    retry: Option<u64>,
    has_fields: bool,
    events: Vec<SseEvent>,
    dropped_bytes: u64,
}

impl SseParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// 喂一段字节。事件在内部排队，调用方用 [`SseParser::take_events`] 取走。
    pub fn push(&mut self, chunk: &[u8]) {
        if self.ended || chunk.is_empty() {
            return;
        }
        let mut text = self.decoder.write(chunk);
        if !self.started {
            self.started = true;
            if text.starts_with(BOM) {
                text.remove(0);
            }
        }
        if text.is_empty() {
            return;
        }
        self.feed(&text);
    }

    /// 喂一段已经解码好的文本（测试、以及上游声明 charset 的场景）。
    pub fn push_str(&mut self, text: &str) {
        if self.ended || text.is_empty() {
            return;
        }
        let mut owned = text.to_string();
        if !self.started {
            self.started = true;
            if owned.starts_with(BOM) {
                owned.remove(0);
            }
        }
        if owned.is_empty() {
            return;
        }
        self.feed(&owned);
    }

    /// 结束：flush 解码器残留、悬挂的 CR、最后一行，以及最后那个事件。
    pub fn end(&mut self) {
        if self.ended {
            return;
        }
        self.ended = true;
        let tail = self.decoder.finish();
        if !tail.is_empty() {
            self.feed(&tail);
        }
        if self.pending_cr {
            self.pending_cr = false;
            self.emit_line();
        }
        if !self.line.is_empty() {
            self.emit_line();
        }
        self.dispatch();
    }

    /// 取走已排队的事件。
    pub fn take_events(&mut self) -> Vec<SseEvent> {
        std::mem::take(&mut self.events)
    }

    /// 当前未完成行的长度（字节）。只用于自检和测试。
    pub fn line_len(&self) -> usize {
        self.line.len()
    }

    /// 因超限被丢弃的字节数。
    pub fn dropped_bytes(&self) -> u64 {
        self.dropped_bytes
    }

    pub fn is_ended(&self) -> bool {
        self.ended
    }

    fn feed(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let mut text = text;

        // 还在已丢弃的"超长行"里面：连换行一起吞掉。
        // 不做这一步，丢弃点之后那半截会自成一条字段行，被当成几 MB 的垃圾事件转发出去。
        if self.dropping {
            let end = text
                .char_indices()
                .find(|(_, c)| *c == '\n' || *c == '\r')
                .map(|(i, _)| i);
            match end {
                None => return,
                Some(k) => {
                    self.dropping = false;
                    let next = k + 1;
                    text = &text[next..];
                    if text.is_empty() {
                        return;
                    }
                }
            }
        }

        let mut i = 0usize;
        let mut start = 0usize;
        if self.pending_cr {
            self.pending_cr = false;
            if text.starts_with('\n') {
                start = 1;
                i = 1;
            }
            self.emit_line();
        }

        while i < text.len() {
            let ch = text[i..].chars().next().expect("char boundary");
            match ch {
                '\n' => {
                    self.line.push_str(&text[start..i]);
                    self.emit_line();
                    i += 1;
                    start = i;
                }
                '\r' => {
                    self.line.push_str(&text[start..i]);
                    let after = i + 1;
                    if after < text.len() {
                        if text[after..].starts_with('\n') {
                            i = after + 1;
                        } else {
                            i = after;
                        }
                        self.emit_line();
                        start = i;
                    } else {
                        // CR 落在 chunk 末尾：可能是 CRLF 的前半，等下一包
                        self.pending_cr = true;
                        i = after;
                        start = after;
                    }
                }
                _ => i += ch.len_utf8(),
            }
        }

        if start < text.len() {
            self.line.push_str(&text[start..]);
            if self.line.len() > MAX_SSE_LINE {
                self.drop_runaway_line();
            }
        }
    }

    fn drop_runaway_line(&mut self) {
        self.dropping = true;
        self.dropped_bytes = self.dropped_bytes.saturating_add(self.line.len() as u64);
        self.line.clear();
        self.reset_event_state();
    }

    fn reset_event_state(&mut self) {
        self.data_lines.clear();
        self.field_lines.clear();
        self.event_name.clear();
        self.event_id = None;
        self.retry = None;
        self.has_fields = false;
    }

    fn emit_line(&mut self) {
        let line = std::mem::take(&mut self.line);

        // 整行到达但本身就超限，结果必须和"跨 chunk 长出来"一致，
        // 否则同一段流的行为会取决于 TCP 怎么切。
        if line.len() > MAX_SSE_LINE {
            self.dropped_bytes = self.dropped_bytes.saturating_add(line.len() as u64);
            self.reset_event_state();
            return;
        }

        if line.is_empty() {
            self.dispatch();
            return;
        }
        if line.starts_with(':') {
            // 注释行：不进 field_lines，否则会污染 raw
            return;
        }

        let (field, value) = match line.find(':') {
            Some(at) => {
                let raw = &line[at + 1..];
                let v = raw.strip_prefix(' ').unwrap_or(raw);
                (&line[..at], v)
            }
            None => (line.as_str(), ""),
        };

        match field {
            "data" => self.data_lines.push(value.to_string()),
            "event" => self.event_name = value.to_string(),
            "id" => {
                if !value.contains('\u{0}') {
                    self.event_id = Some(value.to_string());
                }
            }
            "retry" => {
                if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
                    if let Ok(n) = value.parse::<u64>() {
                        self.retry = Some(n);
                    }
                }
            }
            _ => {}
        }

        self.field_lines.push(line);
        self.has_fields = true;
    }

    fn dispatch(&mut self) {
        if !self.has_fields && self.data_lines.is_empty() {
            return;
        }
        let data = self.data_lines.join("\n");
        let raw = if self.has_fields {
            format!("{}\n\n", self.field_lines.join("\n"))
        } else {
            String::new()
        };
        let ev = SseEvent {
            event: std::mem::take(&mut self.event_name),
            data,
            data_lines: std::mem::take(&mut self.data_lines),
            id: self.event_id.take(),
            retry: self.retry.take(),
            raw,
        };
        self.field_lines.clear();
        self.has_fields = false;
        self.events.push(ev);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed_all(chunks: &[&[u8]]) -> SseParser {
        let mut p = SseParser::new();
        for c in chunks {
            p.push(c);
        }
        p.end();
        p
    }

    #[test]
    fn parses_simple_event() {
        let mut p = feed_all(&[b"data: {\"a\":1}\n\n"]);
        let evs = p.take_events();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].data, "{\"a\":1}");
        assert_eq!(evs[0].raw, "data: {\"a\":1}\n\n");
    }

    #[test]
    fn joins_multiple_data_lines() {
        let mut p = feed_all(&[b"data: a\ndata: b\n\n"]);
        let evs = p.take_events();
        assert_eq!(evs[0].data, "a\nb");
        assert_eq!(evs[0].data_lines, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn keeps_event_id_and_retry() {
        let mut p = feed_all(&[b"event: chunk\nid: 7\nretry: 1500\ndata: x\n\n"]);
        let evs = p.take_events();
        assert_eq!(evs[0].event, "chunk");
        assert_eq!(evs[0].id.as_deref(), Some("7"));
        assert_eq!(evs[0].retry, Some(1500));
        assert_eq!(evs[0].raw, "event: chunk\nid: 7\nretry: 1500\ndata: x\n\n");
    }

    #[test]
    fn ignores_nul_in_id_and_non_numeric_retry() {
        let mut p = feed_all(&[b"id: a\0b\nretry: 12x\ndata: x\n\n"]);
        let evs = p.take_events();
        assert_eq!(evs[0].id, None);
        assert_eq!(evs[0].retry, None);
    }

    #[test]
    fn accepts_crlf_and_bare_cr() {
        let mut p = feed_all(&[b"data: a\r\n\r\ndata: b\r\r"]);
        let evs = p.take_events();
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0].data, "a");
        assert_eq!(evs[1].data, "b");
    }

    #[test]
    fn crlf_split_across_chunks() {
        let mut p = SseParser::new();
        p.push(b"data: c\r");
        p.push(b"\n\r\n");
        p.end();
        let evs = p.take_events();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].data, "c");
    }

    #[test]
    fn flushes_last_event_without_trailing_newline() {
        let mut p = SseParser::new();
        p.push(b"data: tail");
        assert!(p.take_events().is_empty());
        p.end();
        let evs = p.take_events();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].data, "tail");
    }

    #[test]
    fn strips_bom_from_first_chunk() {
        let mut p = SseParser::new();
        p.push(b"\xef\xbb\xbfdata: a\n\n");
        p.end();
        let evs = p.take_events();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].data, "a");
    }

    #[test]
    fn utf8_split_across_chunk_boundaries() {
        let text = "data: 中文🙂\n\n".as_bytes().to_vec();
        let mut p = SseParser::new();
        for b in &text {
            p.push(&[*b]);
        }
        p.end();
        let evs = p.take_events();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].data, "中文🙂");
    }

    #[test]
    fn comments_do_not_pollute_raw() {
        let mut p = feed_all(&[b": keepalive\ndata: a\n\n"]);
        let evs = p.take_events();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].data, "a");
        assert_eq!(evs[0].raw, "data: a\n\n");
    }

    #[test]
    fn field_without_colon_is_kept_verbatim() {
        let mut p = feed_all(&[b"data\ndata: b\n\n"]);
        let evs = p.take_events();
        assert_eq!(evs[0].data, "\nb");
        assert_eq!(evs[0].raw, "data\ndata: b\n\n");
    }

    #[test]
    fn only_one_space_after_colon_is_stripped() {
        let mut p = feed_all(&[b"data:  two spaces\n\n"]);
        let evs = p.take_events();
        assert_eq!(evs[0].data, " two spaces");
    }

    #[test]
    fn runaway_line_is_capped_and_dropped() {
        let mut p = SseParser::new();
        let chunk = vec![b'x'; 64 * 1024];
        for _ in 0..192 {
            p.push(&chunk);
        }
        assert!(p.line_len() <= MAX_SSE_LINE, "line buffer is capped");
        assert!(p.take_events().is_empty(), "no half event is queued");
        assert!(p.dropped_bytes() > 0);

        // 丢弃之后解析器必须还能工作：先把这个物理行结束掉
        p.push(b"\n\n");
        p.push(b"data: {\"a\":1}\n\n");
        p.push(b"data: [DONE]\n\n");
        p.end();
        let evs = p.take_events();
        assert_eq!(evs.last().map(|e| e.data.as_str()), Some("[DONE]"));
        assert!(evs.iter().any(|e| e.data == "{\"a\":1}"));
        assert!(
            evs.iter().all(|e| e.raw.len() <= MAX_SSE_LINE),
            "the dropped fragment never reaches the event stream"
        );
    }

    #[test]
    fn oversized_whole_line_is_dropped() {
        let mut p = SseParser::new();
        p.push(b"data: ");
        p.push_str(&"y".repeat(MAX_SSE_LINE + 16));
        assert!(p.take_events().is_empty());
        p.push(b"\n\n");
        p.end();
        assert!(p.take_events().is_empty(), "oversized whole line is dropped");
    }

    #[test]
    fn event_after_oversized_line_still_parses() {
        let mut p = SseParser::new();
        p.push_str(&format!("data: {}\n\n", "y".repeat(MAX_SSE_LINE + 16)));
        p.push(b"data: ok\n\n");
        p.end();
        let evs = p.take_events();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].data, "ok");
    }

    #[test]
    fn empty_chunks_and_post_end_pushes_are_noops() {
        let mut p = SseParser::new();
        p.push(b"");
        p.push(b"data: a\n\n");
        p.end();
        p.push(b"data: late\n\n");
        p.end();
        let evs = p.take_events();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].data, "a");
    }
}
