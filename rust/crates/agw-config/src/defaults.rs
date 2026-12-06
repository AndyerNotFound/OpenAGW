//! `applyDefaults` from `../config.js`, ported step by step.
//!
//! This runs on the raw JSON object, mutating it in place, because the Node gateway writes the
//! normalised object straight back to disk. Anything the gateway does not understand is left
//! untouched; anything it does understand is clamped, defaulted and re-shaped exactly once.

use serde_json::{Map, Number, Value};

use crate::model::ProxySpec;

pub use agw_core::util::js_string;

/// `permissions.list`: arrays only, trimmed, falsy entries dropped.
pub fn list_of(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::Array(items)) => items
            .iter()
            .map(|x| match x {
                Value::Null => String::new(),
                other => js_string(other).trim().to_string(),
            })
            .filter(|s| !s.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

fn num(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0.0),
        Some(Value::Bool(b)) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        _ => 0.0,
    }
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        Some(Value::Null) | None => false,
        Some(other) => agw_core::util::truthy(other),
    }
}

fn set_num(obj: &mut Map<String, Value>, key: &str, v: i64) {
    obj.insert(key.to_string(), Value::Number(Number::from(v)));
}

/// `normalizeProxy`: accepts the object form and the `scheme://user:pass@host:port` string.
pub fn normalize_proxy(v: &Value) -> Option<Value> {
    let spec = ProxySpec::from_value(v)?;
    let mut o = Map::new();
    o.insert("type".to_string(), Value::String(spec.kind));
    o.insert("host".to_string(), Value::String(spec.host));
    o.insert("port".to_string(), Value::Number(Number::from(spec.port)));
    if let Some(u) = spec.username {
        o.insert("username".to_string(), Value::String(u));
    }
    if let Some(p) = spec.password {
        o.insert("password".to_string(), Value::String(p));
    }
    Some(Value::Object(o))
}

/// `normalizeChannelPath`: must start with `/`, and may not be a whole URL.
pub fn normalize_channel_path(v: Option<&Value>, warnings: &mut Vec<String>) -> Option<String> {
    let raw = v.and_then(Value::as_str).unwrap_or("").trim();
    if raw.is_empty() {
        return None;
    }
    if raw.starts_with("http://") || raw.starts_with("https://") {
        warnings.push(format!("[config] 渠道 path 不能是完整 URL, 已忽略: {raw}"));
        return None;
    }
    Some(if raw.starts_with('/') { raw.to_string() } else { format!("/{raw}") })
}

fn sanitize_mdns_name(raw: &str) -> String {
    let cleaned: String = raw.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').take(63).collect();
    cleaned
}

fn pick_in_range(v: Option<&Value>, lo: f64, hi: f64, def: f64) -> i64 {
    let n = num(v);
    if !n.is_finite() || n <= 0.0 {
        return def as i64;
    }
    n.round().clamp(lo, hi) as i64
}

pub fn apply_defaults(value: &mut Value, warnings: &mut Vec<String>) {
    if !value.is_object() {
        *value = Value::Object(Map::new());
    }
    let obj = value.as_object_mut().expect("object ensured above");

    // Parameter removed: extended endpoints / Responses are fixed on.
    obj.remove("openaiExtras");

    // ---- listen
    if !obj.get("listen").map(Value::is_object).unwrap_or(false) {
        obj.insert("listen".to_string(), Value::Object(Map::new()));
    }
    {
        let listen = obj.get_mut("listen").unwrap().as_object_mut().unwrap();
        let port = num(listen.get("port"));
        let port = if port > 0.0 { port as u16 } else { 16384 };
        listen.insert("port".to_string(), Value::Number(Number::from(port)));
        let host = listen.get("host").and_then(Value::as_str).unwrap_or("").to_string();
        listen.insert("host".to_string(), Value::String(if host.is_empty() { "0.0.0.0".to_string() } else { host }));
    }

    // ---- apiKeys: clamp limits, normalise whitelists
    if let Some(keys) = obj.get_mut("apiKeys").and_then(Value::as_array_mut) {
        for k in keys.iter_mut() {
            let Some(k) = k.as_object_mut() else { continue };
            if k.get("key").and_then(Value::as_str).unwrap_or("").is_empty() {
                continue;
            }
            if k.contains_key("rpm") {
                let v = num(k.get("rpm")).clamp(0.0, 1_000_000.0).floor() as i64;
                set_num(k, "rpm", v);
            }
            if k.contains_key("tpm") {
                let v = num(k.get("tpm")).clamp(0.0, 1_000_000_000.0).floor() as i64;
                set_num(k, "tpm", v);
            }
            for f in ["models", "channels", "branches"] {
                if k.contains_key(f) {
                    let list: Vec<Value> = list_of(k.get(f)).into_iter().take(200).map(Value::String).collect();
                    k.insert(f.to_string(), Value::Array(list));
                }
            }
        }
        keys.retain(|k| k.get("key").and_then(Value::as_str).map(|s| !s.is_empty()).unwrap_or(false));
    } else {
        obj.insert("apiKeys".to_string(), Value::Array(Vec::new()));
    }

    // Multi-user support was removed; drop the legacy tables so they are never written back.
    obj.remove("users");
    obj.remove("registration");
    obj.remove("webTokenPrev");
    obj.remove("webTokenPrevUntil");

    // ---- redact: `enable` is the instance master switch, `response` the outbound direction
    if !obj.get("redact").map(Value::is_object).unwrap_or(false) {
        obj.insert("redact".to_string(), Value::Object(Map::new()));
    }
    {
        let r = obj.get_mut("redact").unwrap().as_object_mut().unwrap();
        let enable = !matches!(r.get("enable"), Some(Value::Bool(false)));
        r.insert("enable".to_string(), Value::Bool(enable));
        r.insert("response".to_string(), Value::Bool(truthy(r.get("response"))));
        let extra: Vec<Value> = r
            .get("extra")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter(|x| x.as_str().map(|s| !s.is_empty()).unwrap_or(false)).cloned().collect())
            .unwrap_or_default();
        r.insert("extra".to_string(), Value::Array(extra));
    }

    // ---- key card length (8-128, default 24; `sk-` prefix excluded)
    let key_length = num(obj.get("keyLength"));
    let key_length = if key_length > 0.0 { key_length as i64 } else { 24 };
    set_num(obj, "keyLength", key_length.clamp(8, 128));

    // ---- success-rate probe (off by default to save tokens)
    if !obj.get("probe").map(Value::is_object).unwrap_or(false) {
        obj.insert("probe".to_string(), Value::Object(Map::new()));
    }
    {
        let p = obj.get_mut("probe").unwrap().as_object_mut().unwrap();
        p.insert("enable".to_string(), Value::Bool(truthy(p.get("enable"))));
        let interval = num(p.get("intervalMin"));
        set_num(p, "intervalMin", if interval >= 1.0 { interval as i64 } else { 10 });
        if p.get("mode").and_then(Value::as_str).unwrap_or("").is_empty() {
            p.insert("mode".to_string(), Value::String("models".to_string()));
        }
    }

    // ---- model sync: on by default; `intervalMin` (fetch=<minutes>) wins over hours
    if !obj.get("modelSync").map(Value::is_object).unwrap_or(false) {
        obj.insert("modelSync".to_string(), Value::Object(Map::new()));
    }
    {
        let m = obj.get_mut("modelSync").unwrap().as_object_mut().unwrap();
        m.insert("enable".to_string(), Value::Bool(!matches!(m.get("enable"), Some(Value::Bool(false)))));
        let hours = num(m.get("intervalHours"));
        set_num(m, "intervalHours", if hours >= 1.0 { hours as i64 } else { 24 });
        let mins = num(m.get("intervalMin"));
        let mins_value = if mins > 0.0 { Value::Number(Number::from(mins as i64)) } else { Value::Null };
        m.insert("intervalMin".to_string(), mins_value);
    }

    // ---- admin profile / panel / session expiry
    if !obj.get("adminProfile").map(Value::is_object).unwrap_or(false) {
        obj.insert("adminProfile".to_string(), Value::Object(Map::new()));
    }
    {
        let a = obj.get_mut("adminProfile").unwrap().as_object_mut().unwrap();
        for f in ["name", "avatar", "profile", "other"] {
            let v = a.get(f).and_then(Value::as_str).unwrap_or("").to_string();
            a.insert(f.to_string(), Value::String(v));
        }
    }
    if !obj.get("panel").map(Value::is_object).unwrap_or(false) {
        obj.insert("panel".to_string(), Value::Object(Map::new()));
    }
    {
        let p = obj.get_mut("panel").unwrap().as_object_mut().unwrap();
        p.insert("openBrowser".to_string(), Value::Bool(!matches!(p.get("openBrowser"), Some(Value::Bool(false)))));
    }
    let expire = num(obj.get("adminExpireAt"));
    set_num(obj, "adminExpireAt", if expire > 0.0 { expire as i64 } else { 0 });

    // ---- body / timeouts / retries
    let max_body = num(obj.get("maxBodyBytes"));
    set_num(obj, "maxBodyBytes", if max_body > 0.0 { max_body as i64 } else { 64 * 1024 * 1024 });
    let connect = num(obj.get("connectTimeout"));
    set_num(obj, "connectTimeout", if connect > 0.0 { connect as i64 } else { 15000 });
    let response = num(obj.get("responseTimeout"));
    set_num(obj, "responseTimeout", if response > 0.0 { response as i64 } else { 180000 });
    if !obj.contains_key("connRetry") {
        set_num(obj, "connRetry", 2);
    }
    let cors = !matches!(obj.get("cors"), Some(Value::Bool(false)));
    obj.insert("cors".to_string(), Value::Bool(cors));

    // ---- gateway log file
    let log_src = obj.get("log").and_then(Value::as_object).cloned().unwrap_or_default();
    let max_bytes =
        pick_in_range(log_src.get("maxBytes"), 32.0 * 1024.0, 32.0 * 1024.0 * 1024.0, (8 * 1024 * 1024) as f64);
    let buf_bytes = pick_in_range(log_src.get("bufferBytes"), 8.0 * 1024.0, 8.0 * 1024.0 * 1024.0, (64 * 1024) as f64);
    let mut log = Map::new();
    set_num(&mut log, "maxBytes", max_bytes);
    set_num(&mut log, "bufferBytes", buf_bytes.min(max_bytes));
    obj.insert("log".to_string(), Value::Object(log));

    // ---- TLS: `listen.tls` is a legacy alias; one entry point per instance
    let mut tls = obj.get("tls").cloned().filter(Value::is_object).unwrap_or_else(|| Value::Object(Map::new()));
    if !tls.is_object() {
        tls = Value::Object(Map::new());
    }
    if tls.get("enable").and_then(Value::as_bool).unwrap_or(false) {
        let t = tls.as_object_mut().unwrap();
        let cert = t.get("cert").and_then(Value::as_str).unwrap_or("").to_string();
        let key = t.get("key").and_then(Value::as_str).unwrap_or("").to_string();
        t.insert("cert".to_string(), Value::String(if cert.is_empty() { "cert.pem".to_string() } else { cert }));
        t.insert("key".to_string(), Value::String(if key.is_empty() { "key.pem".to_string() } else { key }));
        t.remove("port");
    }
    obj.insert("tls".to_string(), tls);

    // ---- mDNS / DNS-SD
    if !obj.get("mdns").map(Value::is_object).unwrap_or(false) {
        obj.insert("mdns".to_string(), Value::Object(Map::new()));
    }
    {
        let m = obj.get_mut("mdns").unwrap().as_object_mut().unwrap();
        m.insert("enable".to_string(), Value::Bool(truthy(m.get("enable"))));
        let raw = m.get("name").and_then(Value::as_str).unwrap_or("").trim().to_string();
        let clean = sanitize_mdns_name(&raw);
        if !raw.is_empty() && clean.is_empty() {
            warnings.push("[config] mdns.name 只能包含字母/数字/连字符, 已回退 openagw".to_string());
        }
        m.insert("name".to_string(), Value::String(if clean.is_empty() { "openagw".to_string() } else { clean }));
    }

    // ---- adminKey merged into webToken (the single admin credential)
    if let Some(admin_key) = obj.get("adminKey").and_then(Value::as_str).map(str::to_string) {
        let has_token = obj.get("webToken").and_then(Value::as_str).unwrap_or("").is_empty();
        if has_token {
            obj.insert("webToken".to_string(), Value::String(admin_key));
        }
    }
    obj.remove("adminKey");
    let token = obj.get("webToken").and_then(Value::as_str).unwrap_or("").to_string();
    obj.insert("webToken".to_string(), Value::String(token));

    // ---- proxies
    let mut proxies = Map::new();
    for (k, v) in obj.get("proxies").and_then(Value::as_object).cloned().unwrap_or_default() {
        match normalize_proxy(&v) {
            Some(n) => {
                proxies.insert(k, n);
            }
            None => warnings.push(format!("[config] 跳过无效代理 \"{k}\"")),
        }
    }
    if proxies.is_empty() {
        for (k, v) in obj.get("proxyList").and_then(Value::as_object).cloned().unwrap_or_default() {
            match normalize_proxy(&v) {
                Some(n) => {
                    proxies.insert(k, n);
                }
                None => warnings.push(format!("[config] 跳过无效代理 \"{k}\"")),
            }
        }
    }
    obj.insert("proxies".to_string(), Value::Object(proxies));

    // ---- channels: validate, then rewrite with only the fields the runtime understands
    let channels_in: Vec<Value> = obj
        .get("channels")
        .and_then(Value::as_array)
        .cloned()
        .or_else(|| obj.get("channelList").and_then(Value::as_array).cloned())
        .unwrap_or_default();

    let mut channels: Vec<Value> = Vec::new();
    for (idx, ch) in channels_in.iter().enumerate() {
        let Some(src) = ch.as_object() else { continue };
        let kind = src.get("type").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
        if !matches!(kind.as_str(), "openai" | "gemini" | "claude") {
            warnings.push(format!("[config] 渠道 #{} type 无效(应为 openai/gemini/claude), 跳过", idx + 1));
            continue;
        }
        let base_url_raw = src.get("baseUrl").and_then(Value::as_str).unwrap_or("");
        if base_url_raw.is_empty() {
            let fallback = (idx + 1).to_string();
            warnings.push(format!(
                "[config] 渠道 \"{}\" 缺 baseUrl, 跳过",
                src.get("name").and_then(Value::as_str).unwrap_or(fallback.as_str())
            ));
            continue;
        }
        let name = src
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("channel-{}", idx + 1));
        let base_url = base_url_raw.trim_end_matches('/').to_string();
        let api_key = match src.get("apiKey") {
            Some(Value::Null) | None => String::new(),
            Some(v) => js_string(v),
        };

        let mut out = Map::new();
        out.insert("name".to_string(), Value::String(name.clone()));
        out.insert("type".to_string(), Value::String(kind.clone()));
        out.insert("baseUrl".to_string(), Value::String(base_url));
        if let Some(p) = normalize_channel_path(src.get("path"), warnings) {
            out.insert("path".to_string(), Value::String(p));
        } else {
            out.insert("path".to_string(), Value::Null);
        }
        out.insert("apiKey".to_string(), Value::String(api_key.clone()));
        match src.get("proxy") {
            Some(v) if !v.is_null() && v.as_str() != Some("") => {
                out.insert("proxy".to_string(), v.clone());
            }
            _ => {
                out.insert("proxy".to_string(), Value::Null);
            }
        }
        out.insert("insecure".to_string(), Value::Bool(truthy(src.get("insecure"))));
        match src.get("models") {
            Some(Value::Array(a)) => {
                out.insert("models".to_string(), Value::Array(a.iter().map(|m| Value::String(js_string(m))).collect()));
            }
            _ => {
                out.insert("models".to_string(), Value::Null);
            }
        }
        match src.get("modelMap") {
            Some(Value::Object(m)) => {
                out.insert("modelMap".to_string(), Value::Object(m.clone()));
            }
            _ => {
                out.insert("modelMap".to_string(), Value::Null);
            }
        }
        out.insert("default".to_string(), Value::Bool(truthy(src.get("default"))));
        set_num(&mut out, "delayMs", num(src.get("delayMs")).max(0.0) as i64);
        let lock_at = num(src.get("lockAt"));
        out.insert(
            "lockAt".to_string(),
            if lock_at > 0.0 { Value::Number(Number::from(lock_at as i64)) } else { Value::Null },
        );
        let lock_until = num(src.get("lockUntil"));
        out.insert(
            "lockUntil".to_string(),
            if lock_until > 0.0 { Value::Number(Number::from(lock_until as i64)) } else { Value::Null },
        );
        if let Some(ur) = src.get("useResponses") {
            out.insert("useResponses".to_string(), Value::Bool(truthy(Some(ur))));
        }
        out.insert("probe".to_string(), Value::Bool(truthy(src.get("probe"))));
        out.insert("addUsage".to_string(), Value::Bool(!matches!(src.get("addUsage"), Some(Value::Bool(false)))));
        if let Some(v) = src.get("anthropicVersion").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            out.insert("anthropicVersion".to_string(), Value::String(v.to_string()));
        }
        for f in ["balanceUrl", "balancePath", "balanceUnit"] {
            if let Some(v) = src.get(f).and_then(Value::as_str).filter(|s| !s.is_empty()) {
                out.insert(f.to_string(), Value::String(v.to_string()));
            }
        }
        if let Some(v) = src.get("warnBelow") {
            let keep = match v {
                Value::Null => None,
                Value::String(s) if s.is_empty() => None,
                Value::String(s) => Some(Value::String(s.clone())),
                other => Some(Value::String(other.to_string())),
            };
            if let Some(k) = keep {
                out.insert("warnBelow".to_string(), k);
            }
        }
        if let Some(v) = src.get("paramOverride").filter(|v| !v.is_null()) {
            out.insert("paramOverride".to_string(), v.clone());
        }

        if !api_key.is_ascii() {
            warnings.push(format!(
                "⚠ [config] 渠道 \"{name}\" 的 apiKey 含中文/非ASCII字符(像占位符?), 请求会失败, 请填入真实 Key"
            ));
        } else if api_key.is_empty() {
            warnings.push(format!("⚠ [config] 渠道 \"{name}\" 没有填 apiKey"));
        }

        channels.push(Value::Object(out));
    }
    obj.insert("channels".to_string(), Value::Array(channels));
    obj.remove("channelList");

    // ---- balance aggregation FX: no built-in rates (they go stale)
    if !obj.get("balanceFx").map(Value::is_object).unwrap_or(false) {
        obj.insert("balanceFx".to_string(), Value::Object(Map::new()));
    }
    {
        let fx = obj.get_mut("balanceFx").unwrap().as_object_mut().unwrap();
        let base = fx.get("base").and_then(Value::as_str).unwrap_or("").trim().to_string();
        let base = if base.is_empty() { "CNY".to_string() } else { base };
        let mut rates = fx.get("rates").and_then(Value::as_object).cloned().unwrap_or_default();
        if num(rates.get(&base)) <= 0.0 {
            rates.insert(base.clone(), Value::Number(Number::from(1)));
        }
        fx.insert("base".to_string(), Value::String(base));
        fx.insert("rates".to_string(), Value::Object(rates));
    }

    // ---- circuit breaker: off by default
    if !obj.get("breaker").map(Value::is_object).unwrap_or(false) {
        obj.insert("breaker".to_string(), Value::Object(Map::new()));
    }
    {
        let b = obj.get_mut("breaker").unwrap().as_object_mut().unwrap();
        b.insert("enable".to_string(), Value::Bool(truthy(b.get("enable"))));
        for (field, def) in [("threshold", 3), ("windowSec", 60), ("cooldownSec", 120)] {
            if num(b.get(field)) <= 0.0 {
                set_num(b, field, def);
            }
        }
    }

    let route_random = truthy(obj.get("routeRandom"));
    obj.insert("routeRandom".to_string(), Value::Bool(route_random));

    if obj.get("paramOverride").map(|v| v.is_null()).unwrap_or(false) {
        obj.remove("paramOverride");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn defaults(v: Value) -> (Value, Vec<String>) {
        let mut v = v;
        let mut w = Vec::new();
        apply_defaults(&mut v, &mut w);
        (v, w)
    }

    #[test]
    fn listen_and_timeouts_get_defaults() {
        let (v, _) = defaults(json!({}));
        assert_eq!(v["listen"]["port"], 16384);
        assert_eq!(v["listen"]["host"], "0.0.0.0");
        assert_eq!(v["connectTimeout"], 15000);
        assert_eq!(v["connRetry"], 2);
        assert_eq!(v["cors"], true);
    }

    #[test]
    fn invalid_channels_are_dropped_with_a_warning() {
        let (v, w) = defaults(json!({"channels":[{"type":"nope","baseUrl":"x"},{"type":"openai"}]}));
        assert_eq!(v["channels"].as_array().unwrap().len(), 0);
        assert_eq!(w.len(), 2);
    }

    #[test]
    fn channel_fields_are_normalised() {
        let (v, _) = defaults(json!({
            "channels":[{"name":"a","type":"OpenAI","baseUrl":"https://x/","apiKey":"sk-1","path":"v1/x","delayMs":-5,"models":["m"]}]
        }));
        let ch = &v["channels"][0];
        assert_eq!(ch["type"], "openai");
        assert_eq!(ch["baseUrl"], "https://x");
        assert_eq!(ch["path"], "/v1/x");
        assert_eq!(ch["delayMs"], 0);
        assert_eq!(ch["addUsage"], true);
    }

    #[test]
    fn proxy_string_form_is_parsed() {
        let p = normalize_proxy(&json!("socks5://u:p%40ss@127.0.0.1:1080")).unwrap();
        assert_eq!(p["type"], "socks5");
        assert_eq!(p["port"], 1080);
        assert_eq!(p["password"], "p@ss");
        assert!(normalize_proxy(&json!("ftp://x")).is_none());
    }

    #[test]
    fn key_length_is_clamped() {
        let (v, _) = defaults(json!({"keyLength": 999}));
        assert_eq!(v["keyLength"], 128);
    }
}
