//! Typed views over the normalised config object.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use agw_core::Dialect;

use crate::defaults::{apply_defaults, list_of};

/// A parsed proxy endpoint, matching `config.js: normalizeProxy`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProxySpec {
    /// `socks5` or `http`.
    pub kind: String,
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
}

impl ProxySpec {
    pub fn from_value(v: &Value) -> Option<Self> {
        if let Some(obj) = v.as_object() {
            let mut kind = obj.get("type").and_then(Value::as_str).unwrap_or("socks5").to_ascii_lowercase();
            if kind == "socks" || kind == "socks5h" {
                kind = "socks5".to_string();
            }
            let host = obj.get("host").and_then(Value::as_str).unwrap_or("").to_string();
            let port = obj.get("port").and_then(|p| p.as_u64()).unwrap_or(0) as u16;
            if host.is_empty() || port == 0 {
                return None;
            }
            return Some(ProxySpec {
                kind,
                host,
                port,
                username: obj.get("username").and_then(Value::as_str).map(str::to_string),
                password: obj.get("password").and_then(Value::as_str).map(str::to_string),
            });
        }
        let raw = v.as_str()?.trim();
        parse_proxy_url(raw)
    }

    pub fn key(&self) -> String {
        format!(
            "{}:{}:{}:{}:{}",
            self.kind,
            self.username.as_deref().unwrap_or(""),
            self.host,
            self.port,
            self.password.as_deref().unwrap_or("")
        )
    }
}

/// `socks5://user:pass@host:port`, `socks5h://…`, `http://host:port`, `https://…`.
pub fn parse_proxy_url(raw: &str) -> Option<ProxySpec> {
    let (scheme, rest) = raw.split_once("://")?;
    let kind = match scheme.to_ascii_lowercase().as_str() {
        "http" | "https" => "http",
        "socks" | "socks5" | "socks5h" => "socks5",
        _ => return None,
    };
    let rest = rest.trim_end_matches('/');
    let (userinfo, hostport) = match rest.rsplit_once('@') {
        Some((u, h)) => (Some(u), h),
        None => (None, rest),
    };
    let (host, port) = hostport.rsplit_once(':')?;
    if host.is_empty() {
        return None;
    }
    let port: u16 = port.parse().ok()?;
    let (username, password) = match userinfo {
        Some(u) => match u.split_once(':') {
            Some((a, b)) => (Some(percent_decode(a)), Some(percent_decode(b))),
            None => (Some(percent_decode(u)), None),
        },
        None => (None, None),
    };
    Some(ProxySpec { kind: kind.to_string(), host: host.to_string(), port, username, password })
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// One channel, after `config.js` normalisation (unknown fields are dropped there too).
#[derive(Clone, Debug)]
pub struct Channel {
    pub name: String,
    pub dialect: Dialect,
    pub base_url: String,
    /// Channel-level path lock; `None` means "dialect default or client path".
    pub path: Option<String>,
    pub api_key: String,
    pub proxy: Option<ProxySpec>,
    pub insecure: bool,
    pub models: Option<Vec<String>>,
    pub model_map: Option<Map<String, Value>>,
    pub default: bool,
    pub delay_ms: u64,
    pub lock_at: Option<i64>,
    pub lock_until: Option<i64>,
    pub use_responses: bool,
    pub probe: bool,
    pub add_usage: bool,
    pub anthropic_version: Option<String>,
    pub balance_url: Option<String>,
    pub balance_path: Option<String>,
    pub balance_unit: Option<String>,
    pub warn_below: Option<String>,
    pub param_override: Option<Value>,
}

impl Channel {
    pub fn from_value(v: &Value) -> Option<Self> {
        let obj = v.as_object()?;
        let dialect = Dialect::from_channel_type(obj.get("type").and_then(Value::as_str).unwrap_or(""))?;
        let base_url = obj.get("baseUrl").and_then(Value::as_str)?.to_string();
        let name = obj.get("name").and_then(Value::as_str).unwrap_or("channel").to_string();
        let num = |k: &str| obj.get(k).and_then(Value::as_i64);
        let s = |k: &str| obj.get(k).and_then(Value::as_str).map(str::to_string);
        Some(Channel {
            name,
            dialect,
            base_url,
            path: obj.get("path").and_then(Value::as_str).map(str::to_string),
            api_key: s("apiKey").unwrap_or_default(),
            proxy: obj.get("proxy").and_then(ProxySpec::from_value),
            insecure: obj.get("insecure").and_then(Value::as_bool).unwrap_or(false),
            models: obj
                .get("models")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(|m| m.as_str().map(str::to_string)).collect()),
            model_map: obj.get("modelMap").and_then(Value::as_object).cloned(),
            default: obj.get("default").and_then(Value::as_bool).unwrap_or(false),
            delay_ms: num("delayMs").unwrap_or(0).max(0) as u64,
            lock_at: num("lockAt").filter(|n| *n > 0),
            lock_until: num("lockUntil").filter(|n| *n > 0),
            use_responses: obj.get("useResponses").and_then(Value::as_bool).unwrap_or(false),
            probe: obj.get("probe").and_then(Value::as_bool).unwrap_or(false),
            add_usage: obj.get("addUsage").and_then(Value::as_bool).unwrap_or(true),
            anthropic_version: s("anthropicVersion"),
            balance_url: s("balanceUrl"),
            balance_path: s("balancePath"),
            balance_unit: s("balanceUnit"),
            warn_below: s("warnBelow"),
            param_override: obj.get("paramOverride").cloned(),
        })
    }

    /// Locked by `lockAt` … `lockUntil` at epoch-millisecond `now`.
    pub fn locked(&self, now_ms: i64) -> bool {
        let at = self.lock_at.unwrap_or(0);
        let until = self.lock_until.unwrap_or(0);
        if at == 0 && until == 0 {
            return false;
        }
        if at != 0 && now_ms < at {
            return false;
        }
        if until != 0 && now_ms >= until {
            return false;
        }
        true
    }

    pub fn models_include(&self, model: &str) -> bool {
        self.models.as_ref().map(|m| m.iter().any(|x| x == model)).unwrap_or(false)
    }

    /// Upstream model name for a client-facing model: `modelMap` rename wins, otherwise as-is.
    pub fn upstream_model(&self, model: &str) -> String {
        if model.is_empty() {
            return String::new();
        }
        match self.model_map.as_ref().and_then(|m| m.get(model)) {
            Some(v) => crate::defaults::js_string(v),
            None => model.to_string(),
        }
    }
}

/// A card key (`apiKeys` entry).
#[derive(Clone, Debug, Default)]
pub struct ApiKey {
    pub key: String,
    pub name: String,
    pub uid: String,
    pub role: String,
    pub enable: bool,
    pub quota_tokens: i64,
    pub used_tokens: i64,
    pub expires_at: String,
    pub models: Vec<String>,
    pub channels: Vec<String>,
    pub branches: Vec<String>,
    pub rpm: i64,
    pub tpm: i64,
}

impl ApiKey {
    pub fn from_value(v: &Value) -> Option<Self> {
        let obj = v.as_object()?;
        let key = obj.get("key").and_then(Value::as_str)?.to_string();
        let s = |k: &str| obj.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let n = |k: &str| obj.get(k).and_then(Value::as_i64).unwrap_or(0);
        Some(ApiKey {
            key,
            name: s("name"),
            uid: s("uid"),
            role: s("role"),
            enable: obj.get("enable").and_then(Value::as_bool).unwrap_or(true),
            quota_tokens: n("quotaTokens"),
            used_tokens: n("usedTokens"),
            expires_at: s("expiresAt"),
            models: list_of(obj.get("models")),
            channels: list_of(obj.get("channels")),
            branches: list_of(obj.get("branches")),
            rpm: n("rpm"),
            tpm: n("tpm"),
        })
    }

    pub fn is_admin(&self) -> bool {
        self.role == "admin"
    }
}

/// `listen.tls` — one entry point per instance: HTTPS on `listen.port`, never a plaintext twin.
#[derive(Clone, Debug, Default)]
pub struct TlsConfig {
    pub enable: bool,
    pub cert: String,
    pub key: String,
}

pub struct Config {
    /// Normalised config, exactly what would be written back to disk.
    pub value: Value,
    pub path: PathBuf,
    /// Non-fatal fixes applied while normalising (missing api key, dropped channel, …).
    pub warnings: Vec<String>,
}

impl Config {
    pub fn from_value(mut value: Value, path: PathBuf) -> Self {
        let mut warnings = Vec::new();
        apply_defaults(&mut value, &mut warnings);
        Config { value, path, warnings }
    }

    pub fn load(path: impl AsRef<Path>) -> std::io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        let raw = std::fs::read_to_string(&path)?;
        let value: Value =
            serde_json::from_str(&raw).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        Ok(Config::from_value(value, path))
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.value.get(key)
    }

    pub fn str_of(&self, key: &str) -> String {
        self.value.get(key).and_then(Value::as_str).unwrap_or("").to_string()
    }

    pub fn i64_of(&self, key: &str) -> i64 {
        match self.value.get(key) {
            Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)).unwrap_or(0),
            Some(Value::String(s)) => s.trim().parse().unwrap_or(0),
            _ => 0,
        }
    }

    pub fn bool_of(&self, key: &str) -> bool {
        match self.value.get(key) {
            Some(Value::Bool(b)) => *b,
            Some(Value::Null) | None => false,
            Some(other) => agw_core::util::truthy(other),
        }
    }

    pub fn listen(&self) -> (String, u16) {
        let host = self
            .value
            .get("listen")
            .and_then(|l| l.get("host"))
            .and_then(Value::as_str)
            .unwrap_or("0.0.0.0")
            .to_string();
        let port = self.value.get("listen").and_then(|l| l.get("port")).and_then(Value::as_u64).unwrap_or(16384) as u16;
        (host, port)
    }

    pub fn tls(&self) -> TlsConfig {
        let t = self.value.get("tls").cloned().unwrap_or(Value::Object(Map::new()));
        let s = |k: &str, d: &str| t.get(k).and_then(Value::as_str).unwrap_or(d).to_string();
        TlsConfig {
            enable: t.get("enable").and_then(Value::as_bool).unwrap_or(false),
            cert: s("cert", "cert.pem"),
            key: s("key", "key.pem"),
        }
    }

    pub fn channels(&self) -> Vec<Channel> {
        self.value
            .get("channels")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Channel::from_value).collect())
            .unwrap_or_default()
    }

    pub fn api_keys(&self) -> Vec<ApiKey> {
        self.value
            .get("apiKeys")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(ApiKey::from_value).collect())
            .unwrap_or_default()
    }

    /// Values persisted next to the config (announcements.json, log/, …).
    pub fn dir(&self) -> PathBuf {
        self.path.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."))
    }
}
