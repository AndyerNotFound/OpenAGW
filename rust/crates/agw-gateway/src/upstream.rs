//! Building one upstream request — `buildRequestForChannel` in `../sync.js`.
//!
//! Two questions are kept apart, because the Node code learned the hard way that fusing them
//! breaks clients:
//! * `same_wire` — can the request travel verbatim? (same dialect *and* same API surface)
//! * `direct`   — can the response travel verbatim too? (nothing to filter or rewrite)
//!
//! A same-wire request is passed through with only `model` rewritten, so `cache_control`
//! breakpoints, thinking history, logprobs and provider-specific parameters all survive. Only a
//! response-side filter forces the body through the canonical hub.

use agw_config::{Channel, Config};
use agw_core::dialect::{self, BuildOptions};
use agw_core::{Dialect, Request};
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Api {
    Chat,
    Responses,
}

/// `chUsesResponses`: an explicit channel setting wins; otherwise a Responses client passes
/// through to an OpenAI channel's `/v1/responses`.
pub fn up_api(ch: &Channel, client_api: Api) -> Api {
    if ch.dialect != Dialect::OpenAi {
        return Api::Chat;
    }
    if let Some(explicit) = ch.use_responses {
        return if explicit { Api::Responses } else { Api::Chat };
    }
    if client_api == Api::Responses {
        Api::Responses
    } else {
        Api::Chat
    }
}

/// `joinUrl` — three guards against a doubled version segment.
pub fn join_url(base: &str, suffix: &str) -> String {
    let b = base.trim_end_matches('/');
    if suffix == "/v1" && b.ends_with("/v1") {
        return b.to_string();
    }
    if suffix == "/v1beta" && b.ends_with("/v1beta") {
        return b.to_string();
    }
    if let Some(rest) = suffix.strip_prefix("/v1beta/").filter(|_| b.ends_with("/v1beta")) {
        return format!("{b}/{rest}");
    }
    if let Some(rest) = suffix.strip_prefix("/v1/").filter(|_| b.ends_with("/v1")) {
        return format!("{b}/{rest}");
    }
    format!("{b}{suffix}")
}

/// `encodeURIComponent` for a model name placed in a path.
pub fn encode_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        let keep = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~');
        if keep {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[derive(Debug, Clone)]
pub struct Plan {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

pub struct BuildInput<'a> {
    pub client: Dialect,
    pub client_api: Api,
    pub canonical: &'a Request,
    pub upstream_model: &'a str,
    /// The client's raw JSON body, needed for the verbatim path.
    pub client_body: &'a Value,
    /// Gemini clients that asked for `alt=sse`.
    pub alt_sse: bool,
    /// Client's `anthropic-version`, preferred over the default when the channel sets none.
    pub client_anthropic_version: Option<&'a str>,
}

pub fn same_wire(input: &BuildInput<'_>, ch: &Channel) -> bool {
    input.client == ch.dialect && input.client_api == up_api(ch, input.client_api)
}

pub fn build(cfg: &Config, ch: &Channel, input: &BuildInput<'_>) -> Plan {
    let up = up_api(ch, input.client_api);
    let stream = input.canonical.stream;
    let locked = ch.path.as_deref();
    let mut headers: Vec<(String, String)> = vec![("content-type".to_string(), "application/json".to_string())];
    if stream {
        headers.push(("accept".to_string(), "text/event-stream".to_string()));
    }

    let (url, body) = if same_wire(input, ch) {
        let mut body = input.client_body.clone();
        if let Value::Object(obj) = &mut body {
            obj.insert("model".to_string(), Value::String(input.upstream_model.to_string()));
        }
        let url = match ch.dialect {
            Dialect::OpenAi => join_url(
                &ch.base_url,
                locked.unwrap_or(if up == Api::Responses { "/v1/responses" } else { "/v1/chat/completions" }),
            ),
            Dialect::Claude => join_url(&ch.base_url, locked.unwrap_or("/v1/messages")),
            Dialect::Gemini => gemini_url(ch, locked, input.upstream_model, stream, input.alt_sse),
            Dialect::Responses => join_url(&ch.base_url, locked.unwrap_or("/v1/responses")),
        };
        (url, serde_json::to_vec(&body).unwrap_or_else(|_| b"{}".to_vec()))
    } else {
        let mut canonical = input.canonical.clone();
        canonical.model = input.upstream_model.to_string();
        let url = match ch.dialect {
            Dialect::OpenAi => join_url(
                &ch.base_url,
                locked.unwrap_or(if up == Api::Responses { "/v1/responses" } else { "/v1/chat/completions" }),
            ),
            Dialect::Claude => join_url(&ch.base_url, locked.unwrap_or("/v1/messages")),
            Dialect::Gemini => gemini_url(ch, locked, input.upstream_model, stream, true),
            Dialect::Responses => join_url(&ch.base_url, locked.unwrap_or("/v1/responses")),
        };
        let target = match (ch.dialect, up) {
            (Dialect::OpenAi, Api::Responses) => Dialect::Responses,
            (d, _) => d,
        };
        let opts = BuildOptions { add_usage: ch.add_usage };
        let body = dialect::build_upstream_body(&canonical, target, opts);
        (url, serde_json::to_vec(&body).unwrap_or_else(|_| b"{}".to_vec()))
    };

    match ch.dialect {
        Dialect::OpenAi | Dialect::Responses => {
            headers.push(("authorization".to_string(), format!("Bearer {}", ch.api_key)));
        }
        Dialect::Claude => {
            headers.push(("x-api-key".to_string(), ch.api_key.clone()));
            let version = ch
                .anthropic_version
                .clone()
                .or_else(|| input.client_anthropic_version.map(str::to_string))
                .unwrap_or_else(|| "2023-06-01".to_string());
            headers.push(("anthropic-version".to_string(), version));
        }
        Dialect::Gemini => {
            headers.push(("x-goog-api-key".to_string(), ch.api_key.clone()));
        }
    }

    let _ = cfg;
    Plan { url, headers, body }
}

fn gemini_url(ch: &Channel, locked: Option<&str>, model: &str, stream: bool, want_sse: bool) -> String {
    if let Some(p) = locked {
        return join_url(&ch.base_url, p);
    }
    let action = if stream { "streamGenerateContent" } else { "generateContent" };
    let base = join_url(&ch.base_url, &format!("/v1beta/models/{}:{action}", encode_component(model)));
    if stream && want_sse {
        format!("{base}?alt=sse")
    } else {
        base
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn join_url_does_not_double_the_version() {
        assert_eq!(join_url("https://api.x", "/v1/chat/completions"), "https://api.x/v1/chat/completions");
        assert_eq!(join_url("https://api.x/v1", "/v1/chat/completions"), "https://api.x/v1/chat/completions");
        assert_eq!(
            join_url("https://api.x/v1beta", "/v1beta/models/m:generateContent"),
            "https://api.x/v1beta/models/m:generateContent"
        );
        assert_eq!(join_url("https://api.x/v1beta/", "/v1/models/m"), "https://api.x/v1beta/v1/models/m");
    }

    #[test]
    fn model_names_are_url_encoded() {
        assert_eq!(encode_component("gemini-2.5-pro"), "gemini-2.5-pro");
        assert_eq!(encode_component("a/b"), "a%2Fb");
    }

    fn channel(use_responses: Option<bool>) -> Channel {
        Channel {
            name: "a".into(),
            dialect: Dialect::OpenAi,
            base_url: "https://api.x".into(),
            path: None,
            api_key: "k".into(),
            proxy: None,
            insecure: false,
            models: None,
            model_map: None,
            default: false,
            delay_ms: 0,
            lock_at: None,
            lock_until: None,
            use_responses,
            probe: false,
            add_usage: true,
            anthropic_version: None,
            balance_url: None,
            balance_path: None,
            balance_unit: None,
            warn_below: None,
            param_override: None,
        }
    }

    #[test]
    fn responses_channels_reach_the_responses_endpoint() {
        let cfg = Config::from_value(json!({}), std::path::PathBuf::from("/tmp/c.json"));
        let ch = channel(Some(true));
        let body = json!({"model":"m","messages":[]});
        let canonical = dialect::parse_request(&body, Dialect::OpenAi, None);
        let input = BuildInput {
            client: Dialect::OpenAi,
            client_api: Api::Chat,
            canonical: &canonical,
            upstream_model: "m",
            client_body: &body,
            alt_sse: false,
            client_anthropic_version: None,
        };
        let plan = build(&cfg, &ch, &input);
        // An explicit useResponses makes the wire differ (chat client -> responses upstream).
        assert_eq!(plan.url, "https://api.x/v1/responses");
        let sent: Value = serde_json::from_slice(&plan.body).unwrap();
        assert!(sent.get("input").is_some());
    }

    #[test]
    fn explicit_use_responses_false_keeps_the_chat_surface() {
        // `useResponses: false` must beat "a Responses client defaults to the Responses
        // endpoint" — the Node code checks `!== undefined`, so false is a real setting.
        assert_eq!(up_api(&channel(Some(false)), Api::Responses), Api::Chat);
        assert_eq!(up_api(&channel(Some(true)), Api::Chat), Api::Responses);
        assert_eq!(up_api(&channel(None), Api::Responses), Api::Responses);
        assert_eq!(up_api(&channel(None), Api::Chat), Api::Chat);
    }
}
