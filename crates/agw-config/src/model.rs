//! 配置文档的规范化：`config.js` 的 `applyDefaults` + `loadConfig` 的移植。
//!
//! ## 为什么是"就地规范化"而不是强类型反序列化
//!
//! 面板会把整份配置读出来、改几个字段、再写回去。如果 Rust 这边用 `deny_unknown_fields`
//! 或干脆只保留自己认识的字段，用户配置里那些本版本还没实现的东西会被**静默删掉** ——
//! 升级一次 Rust 网关，插件配置、实验性字段、别人手写的注释式字段全没了。
//!
//! 所以这里保留整棵 [`serde_json::Value`]，只按 JS 的规则改写需要改写的键，
//! 其余原样不动。[`ConfigDoc::channels`] 之类的强类型视图是**读**出来的，不是唯一真相。
//!
//! ## 兼容性要点
//!
//! * 数值字段一律走 JS 的 `Number(x) || def` 语义：`0`、`""`、`null`、非数字都回落到默认值；
//! * 渠道只接受 `openai` / `gemini` / `claude` 三种 type，其余整条跳过并记账；
//! * `adminKey` 并入 `webToken` 后删除 —— 这是唯一一处"迁移即破坏"的操作，
//!   但两份凭据并存比丢一个更危险；
//! * `https://` 代理**不再**被悄悄降级成明文 HTTP：`tls` 标志被保留下来，
//!   由 `agw-upstream` 决定拒绝还是实现（P1 第 4 条）。

use serde::Deserialize;
use serde_json::{Map, Value};

use crate::crypto;

/// 默认监听端口。与 `config.js` 一致。
pub const DEFAULT_PORT: u16 = 16384;
/// 默认请求体上限：64 MiB。
pub const DEFAULT_MAX_BODY: f64 = 64.0 * 1024.0 * 1024.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    /// JSON 解析失败。
    Json(String),
    /// 文件读不出来。
    Io(String),
    /// 配置是密文，但没有可用的口令。
    Locked,
    /// 密文解不开。
    Decrypt(String),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Json(m) => write!(f, "invalid config JSON: {m}"),
            Self::Io(m) => write!(f, "cannot read config: {m}"),
            Self::Locked => f.write_str("config is encrypted but no passphrase is available"),
            Self::Decrypt(m) => write!(f, "cannot decrypt config: {m}"),
        }
    }
}

impl std::error::Error for ConfigError {}

/// 规范化过程中被跳过/被纠正的东西。调用方负责把它们写进日志。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NormalizeReport {
    /// 被跳过的渠道，形如 `channel #2: invalid type "foo"`。
    pub skipped_channels: Vec<String>,
    /// 被跳过的代理名。
    pub skipped_proxies: Vec<String>,
    /// 值得提一句但不影响启动的事。
    pub warnings: Vec<String>,
}

impl NormalizeReport {
    fn warn(&mut self, msg: impl Into<String>) {
        self.warnings.push(msg.into());
    }
}

/// 一份配置文档。持有整棵 JSON，规范化只改它认识的键。
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigDoc {
    root: Value,
    /// 来源文件（对应 JS 的 `_configFile`），纯记录用途。
    source: Option<String>,
}

impl ConfigDoc {
    /// 从 JSON 文本解析并规范化。
    pub fn from_json(text: &str) -> Result<(Self, NormalizeReport), ConfigError> {
        let root: Value =
            serde_json::from_str(text).map_err(|e| ConfigError::Json(e.to_string()))?;
        if !root.is_object() {
            return Err(ConfigError::Json("root must be a JSON object".to_string()));
        }
        let mut doc = Self { root, source: None };
        let report = doc.normalize();
        Ok((doc, report))
    }

    /// 从磁盘读取。密文走 `AGWENC1` 解密。
    pub fn from_file(
        path: impl AsRef<std::path::Path>,
        passphrase: Option<&str>,
    ) -> Result<(Self, NormalizeReport), ConfigError> {
        let path = path.as_ref();
        let raw = std::fs::read_to_string(path)
            .map_err(|e| ConfigError::Io(format!("{}: {e}", path.display())))?;
        let text = if crypto::is_enc_text(&raw) {
            let pass = passphrase.ok_or(ConfigError::Locked)?;
            crypto::decrypt_text(&raw, pass).map_err(|e| ConfigError::Decrypt(e.to_string()))?
        } else {
            raw
        };
        let (mut doc, report) = Self::from_json(&text)?;
        doc.source = Some(path.display().to_string());
        Ok((doc, report))
    }

    pub fn value(&self) -> &Value {
        &self.root
    }

    pub fn source(&self) -> Option<&str> {
        self.source.as_deref()
    }

    /// 写回磁盘时用：两空格缩进，与面板的写回格式一致。
    pub fn to_pretty(&self) -> String {
        serde_json::to_string_pretty(&self.root).unwrap_or_else(|_| "{}".to_string())
    }

    /// 按 `applyDefaults` 的规则就地规范化，并做渠道/代理的逐条清洗。
    pub fn normalize(&mut self) -> NormalizeReport {
        let mut report = NormalizeReport::default();
        let Some(root) = self.root.as_object_mut() else {
            return report;
        };

        // 参数已下线：扩展端点与 Responses 现在固定开启
        root.remove("openaiExtras");

        // ---- listen ----
        {
            let listen = ensure_obj(root, "listen");
            let port = num_or(listen.get("port"), f64::from(DEFAULT_PORT));
            listen.insert("port".into(), json_num(port.round()));
            let host = str_or(listen.get("host"), "0.0.0.0");
            listen.insert("host".into(), Value::String(host));
        }

        // ---- apiKeys ----
        if let Some(Value::Array(list)) = root.get_mut("apiKeys") {
            list.retain(|k| {
                k.as_object()
                    .map(|o| !str_or(o.get("key"), "").is_empty())
                    .unwrap_or(false)
            });
            for k in list.iter_mut() {
                let Some(o) = k.as_object_mut() else { continue };
                if o.contains_key("rpm") {
                    let v = clamp_int(o.get("rpm"), 0.0, 1_000_000.0);
                    o.insert("rpm".into(), json_num(v as f64));
                }
                if o.contains_key("tpm") {
                    let v = clamp_int(o.get("tpm"), 0.0, 1_000_000_000.0);
                    o.insert("tpm".into(), json_num(v as f64));
                }
                for field in ["models", "channels", "branches"] {
                    if o.contains_key(field) {
                        let cleaned = clean_list(o.get(field), 200);
                        o.insert(
                            field.into(),
                            Value::Array(cleaned.into_iter().map(Value::String).collect()),
                        );
                    }
                }
            }
        } else {
            root.insert("apiKeys".into(), Value::Array(Vec::new()));
        }

        // ---- 已下线的多用户与旧令牌宽限 ----
        for gone in ["users", "registration", "webTokenPrev", "webTokenPrevUntil"] {
            root.remove(gone);
        }

        // ---- redact ----
        {
            let redact = ensure_obj(root, "redact");
            let enable = redact
                .get("enable")
                .map(|v| v != &Value::Bool(false))
                .unwrap_or(true);
            redact.insert("enable".into(), Value::Bool(enable));
            let response = truthy(redact.get("response"));
            redact.insert("response".into(), Value::Bool(response));
            let extra = clean_list(redact.get("extra"), usize::MAX);
            redact.insert(
                "extra".into(),
                Value::Array(extra.into_iter().map(Value::String).collect()),
            );
        }

        // ---- keyLength ----
        {
            // JS: Math.min(128, Math.max(8, Number(cfg.keyLength) || 24))
            // 默认值必须先于钳制算出来，否则缺省值会被下界 8 顶掉
            let n = num_or(root.get("keyLength"), 24.0);
            let v = n.floor().clamp(8.0, 128.0) as i64;
            root.insert("keyLength".into(), json_num(v as f64));
        }

        // ---- probe ----
        {
            let probe = ensure_obj(root, "probe");
            let enable = truthy(probe.get("enable"));
            probe.insert("enable".into(), Value::Bool(enable));
            let interval = num_or(probe.get("intervalMin"), 10.0).max(1.0);
            probe.insert("intervalMin".into(), json_num(interval.round()));
            let mode = str_or(probe.get("mode"), "models");
            probe.insert("mode".into(), Value::String(mode));
        }

        // ---- modelSync ----
        {
            let ms = ensure_obj(root, "modelSync");
            let enable = ms
                .get("enable")
                .map(|v| v != &Value::Bool(false))
                .unwrap_or(true);
            ms.insert("enable".into(), Value::Bool(enable));
            let hours = num_or(ms.get("intervalHours"), 24.0).max(1.0);
            ms.insert("intervalHours".into(), json_num(hours.round()));
            let minutes = num_or(ms.get("intervalMin"), 0.0);
            let value = if minutes > 0.0 {
                json_num(minutes)
            } else {
                Value::Null
            };
            ms.insert("intervalMin".into(), value);
        }

        // ---- adminProfile ----
        {
            let ap = ensure_obj(root, "adminProfile");
            for field in ["name", "avatar", "profile", "other"] {
                let v = str_or(ap.get(field), "");
                ap.insert(field.into(), Value::String(v));
            }
        }

        // ---- panel ----
        {
            let panel = ensure_obj(root, "panel");
            let open = panel
                .get("openBrowser")
                .map(|v| v != &Value::Bool(false))
                .unwrap_or(true);
            panel.insert("openBrowser".into(), Value::Bool(open));
        }

        // ---- adminExpireAt ----
        {
            let v = num_or(root.get("adminExpireAt"), 0.0);
            let value = if v > 0.0 { json_num(v) } else { json_num(0.0) };
            root.insert("adminExpireAt".into(), value);
        }

        // ---- 超时与上限 ----
        {
            let v = num_or(root.get("maxBodyBytes"), DEFAULT_MAX_BODY);
            root.insert("maxBodyBytes".into(), json_num(v));
            let v = num_or(root.get("connectTimeout"), 15_000.0);
            root.insert("connectTimeout".into(), json_num(v));
            let v = num_or(root.get("responseTimeout"), 180_000.0);
            root.insert("responseTimeout".into(), json_num(v));
            if !root.contains_key("connRetry") {
                root.insert("connRetry".into(), json_num(2.0));
            }
            let cors = root
                .get("cors")
                .map(|v| v != &Value::Bool(false))
                .unwrap_or(true);
            root.insert("cors".into(), Value::Bool(cors));
        }

        // ---- log ----
        {
            let log = ensure_obj(root, "log");
            let max_bytes = clamp_int_range(
                log.get("maxBytes"),
                32.0 * 1024.0,
                32.0 * 1024.0 * 1024.0,
                8.0 * 1024.0 * 1024.0,
            );
            let buffer_bytes = clamp_int_range(
                log.get("bufferBytes"),
                8.0 * 1024.0,
                8.0 * 1024.0 * 1024.0,
                64.0 * 1024.0,
            );
            let buffer_bytes = buffer_bytes.min(max_bytes);
            log.insert("maxBytes".into(), json_num(max_bytes as f64));
            log.insert("bufferBytes".into(), json_num(buffer_bytes as f64));
        }

        // ---- tls ----
        {
            let legacy_listen_tls = root
                .get("listen")
                .and_then(|v| v.as_object())
                .and_then(|o| o.get("tls"))
                .cloned();
            if !root.contains_key("tls") {
                if let Some(v) = legacy_listen_tls {
                    root.insert("tls".into(), v);
                }
            }
            let tls = ensure_obj(root, "tls");
            let enable = truthy(tls.get("enable"));
            tls.insert("enable".into(), Value::Bool(enable));
            if enable {
                let cert = str_or(tls.get("cert"), "cert.pem");
                let key = str_or(tls.get("key"), "key.pem");
                tls.insert("cert".into(), Value::String(cert));
                tls.insert("key".into(), Value::String(key));
            }
            // 每个实例只有一个入口：HTTPS 就在 listen.port 上，不存在明文孪生端口
            tls.remove("port");
        }

        // ---- mdns ----
        {
            let mdns = ensure_obj(root, "mdns");
            let enable = truthy(mdns.get("enable"));
            mdns.insert("enable".into(), Value::Bool(enable));
            let raw = str_or(mdns.get("name"), "");
            let cleaned = sanitize_mdns_name(&raw);
            if !raw.trim().is_empty() && cleaned.is_empty() {
                report.warn("mdns.name 只能包含字母/数字/连字符, 已回退 openagw");
            }
            let name = if cleaned.is_empty() {
                "openagw".to_string()
            } else {
                cleaned
            };
            mdns.insert("name".into(), Value::String(name));
        }

        // ---- adminKey -> webToken（唯一一处会丢字段的迁移）----
        {
            let admin_key = str_or(root.get("adminKey"), "");
            let has_token = root
                .get("webToken")
                .map(|v| !str_or(Some(v), "").is_empty())
                .unwrap_or(false);
            if !admin_key.is_empty() && !has_token {
                root.insert("webToken".into(), Value::String(admin_key));
                report.warn("adminKey 已并入 webToken");
            }
            root.remove("adminKey");
            let token = str_or(root.get("webToken"), "");
            root.insert("webToken".into(), Value::String(token));
        }

        // ---- proxies ----
        {
            let incoming = root
                .get("proxies")
                .or_else(|| root.get("proxyList"))
                .cloned();
            let mut out = Map::new();
            if let Some(Value::Object(map)) = incoming {
                for (name, raw) in map {
                    match normalize_proxy(&raw) {
                        Some(p) => {
                            out.insert(name, p.to_value());
                        }
                        None => report.skipped_proxies.push(name),
                    }
                }
            }
            root.insert("proxies".into(), Value::Object(out));
        }

        // ---- channels ----
        {
            let incoming = root
                .get("channels")
                .or_else(|| root.get("channelList"))
                .cloned();
            let mut out: Vec<Value> = Vec::new();
            if let Some(Value::Array(list)) = incoming {
                for (idx, ch) in list.into_iter().enumerate() {
                    match normalize_channel(&ch, idx + 1) {
                        Ok(v) => out.push(v),
                        Err(reason) => report
                            .skipped_channels
                            .push(format!("channel #{}: {reason}", idx + 1)),
                    }
                }
            }
            root.insert("channels".into(), Value::Array(out));
        }

        // ---- balanceFx ----
        {
            let fx = ensure_obj(root, "balanceFx");
            let base = {
                let b = str_or(fx.get("base"), "CNY").trim().to_string();
                if b.is_empty() { "CNY".to_string() } else { b }
            };
            fx.insert("base".into(), Value::String(base.clone()));
            if !fx.get("rates").map(|v| v.is_object()).unwrap_or(false) {
                fx.insert("rates".into(), Value::Object(Map::new()));
            }
            let rates = ensure_obj(fx, "rates");
            let has_base = rates
                .get(&base)
                .and_then(|v| v.as_f64())
                .map(|n| n > 0.0)
                .unwrap_or(false);
            if !has_base {
                rates.insert(base, json_num(1.0));
            }
        }

        // ---- breaker ----
        {
            let br = ensure_obj(root, "breaker");
            let enable = truthy(br.get("enable"));
            br.insert("enable".into(), Value::Bool(enable));
            for (field, def) in [
                ("threshold", 3.0),
                ("windowSec", 60.0),
                ("cooldownSec", 120.0),
            ] {
                let v = num_or(br.get(field), 0.0);
                let v = if v > 0.0 { v } else { def };
                br.insert(field.into(), json_num(v));
            }
        }

        // ---- routeRandom ----
        {
            let v = truthy(root.get("routeRandom"));
            root.insert("routeRandom".into(), Value::Bool(v));
        }

        report
    }

    // ---------- 只读视图 ----------

    pub fn listen(&self) -> Listen {
        let o = self.root.get("listen").and_then(|v| v.as_object());
        let port = o
            .and_then(|o| o.get("port"))
            .and_then(|v| v.as_u64())
            .map(|n| n.min(u64::from(u16::MAX)) as u16)
            .unwrap_or(DEFAULT_PORT);
        let host = o
            .and_then(|o| o.get("host"))
            .and_then(|v| v.as_str())
            .unwrap_or("0.0.0.0")
            .to_string();
        Listen { host, port }
    }

    /// 规范化之后的渠道列表。
    pub fn channels(&self) -> Vec<Channel> {
        let Some(Value::Array(list)) = self.root.get("channels") else {
            return Vec::new();
        };
        list.iter()
            .filter_map(|v| serde_json::from_value::<Channel>(v.clone()).ok())
            .collect()
    }

    pub fn proxies(&self) -> Vec<(String, ProxyCfg)> {
        let Some(Value::Object(map)) = self.root.get("proxies") else {
            return Vec::new();
        };
        map.iter()
            .filter_map(|(k, v)| ProxyCfg::from_value(v).map(|p| (k.clone(), p)))
            .collect()
    }

    pub fn tls(&self) -> TlsView {
        let o = self.root.get("tls").and_then(|v| v.as_object());
        TlsView {
            enable: o
                .and_then(|o| o.get("enable"))
                .map(|v| truthy(Some(v)))
                .unwrap_or(false),
            cert: o
                .and_then(|o| o.get("cert"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            key: o
                .and_then(|o| o.get("key"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
        }
    }

    /// 从视图直接构造 [`crate::tls::TlsSettings`]。
    pub fn tls_settings(&self) -> crate::tls::TlsSettings {
        let t = self.tls();
        if !t.enable {
            return crate::tls::TlsSettings::disabled();
        }
        crate::tls::TlsSettings::enabled(t.cert, t.key)
    }

    pub fn web_token(&self) -> String {
        self.root
            .get("webToken")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listen {
    pub host: String,
    pub port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsView {
    pub enable: bool,
    pub cert: String,
    pub key: String,
}

/// 渠道视图。字段名与配置文件一一对应。
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Channel {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub base_url: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub proxy: Option<String>,
    #[serde(default)]
    pub insecure: bool,
    #[serde(default)]
    pub models: Option<Vec<String>>,
    #[serde(default)]
    pub model_map: Option<Value>,
    #[serde(default)]
    pub default: bool,
    #[serde(default)]
    pub delay_ms: f64,
    #[serde(default)]
    pub lock_at: Option<f64>,
    #[serde(default)]
    pub lock_until: Option<f64>,
    #[serde(default)]
    pub use_responses: Option<bool>,
    #[serde(default)]
    pub probe: bool,
    #[serde(default = "default_true")]
    pub add_usage: bool,
    #[serde(default)]
    pub anthropic_version: Option<String>,
    #[serde(default)]
    pub balance_url: Option<String>,
    #[serde(default)]
    pub balance_path: Option<String>,
    #[serde(default)]
    pub balance_unit: Option<String>,
    #[serde(default)]
    pub warn_below: Option<String>,
    #[serde(default)]
    pub param_override: Option<Value>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyKind {
    Http,
    Socks5,
}

/// 代理配置。`tls` 记录原始 scheme 是不是 `https://`。
///
/// 旧实现把 `https://` 直接规范化成 `type: "http"`，然后往明文 TCP 上发
/// `Proxy-Authorization`（P1 第 4 条）。这里保留这个事实，
/// 让 `agw-upstream` 必须显式处理，而不是继承一个看不出来的降级。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyCfg {
    pub kind: ProxyKind,
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
    pub tls: bool,
}

impl ProxyCfg {
    /// 原始配置写的是 `https://`，但当前实现只会说明文 HTTP。
    /// 在真正的 TLS 代理落地之前，`agw-upstream` 必须拒绝这种配置。
    pub fn is_downgraded(&self) -> bool {
        self.tls
    }

    fn to_value(&self) -> Value {
        let mut o = Map::new();
        o.insert(
            "type".into(),
            Value::String(match self.kind {
                ProxyKind::Http => "http".to_string(),
                ProxyKind::Socks5 => "socks5".to_string(),
            }),
        );
        o.insert("host".into(), Value::String(self.host.clone()));
        o.insert("port".into(), json_num(f64::from(self.port)));
        if let Some(u) = &self.username {
            o.insert("username".into(), Value::String(u.clone()));
        }
        if let Some(p) = &self.password {
            o.insert("password".into(), Value::String(p.clone()));
        }
        if self.tls {
            o.insert("tls".into(), Value::Bool(true));
        }
        Value::Object(o)
    }

    fn from_value(v: &Value) -> Option<Self> {
        let o = v.as_object()?;
        let kind = match o.get("type").and_then(|v| v.as_str()).unwrap_or("") {
            "http" => ProxyKind::Http,
            "socks5" => ProxyKind::Socks5,
            _ => return None,
        };
        let host = o.get("host").and_then(|v| v.as_str())?.to_string();
        let port = o.get("port").and_then(|v| v.as_u64())? as u16;
        Some(Self {
            kind,
            host,
            port,
            username: o
                .get("username")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            password: o
                .get("password")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            tls: o.get("tls").map(|v| truthy(Some(v))).unwrap_or(false),
        })
    }
}

/// `normalizeProxy` 的移植。字符串形态支持 `socks5://user:pass@host:port` 与 `http://host:port`。
pub fn normalize_proxy(raw: &Value) -> Option<ProxyCfg> {
    if let Some(o) = raw.as_object() {
        let type_raw = o
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("socks5")
            .to_ascii_lowercase();
        let kind = match type_raw.as_str() {
            "socks" | "socks5h" | "socks5" => ProxyKind::Socks5,
            "http" | "https" => ProxyKind::Http,
            _ => return None,
        };
        let host = o
            .get("host")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let port = o.get("port").and_then(js_number).unwrap_or(0.0);
        if host.is_empty() || port <= 0.0 || port > f64::from(u16::MAX) {
            return None;
        }
        return Some(ProxyCfg {
            kind,
            host,
            port: port as u16,
            username: o
                .get("username")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            password: o
                .get("password")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            tls: type_raw == "https",
        });
    }

    let s = raw.as_str()?.trim();
    parse_proxy_url(s)
}

fn parse_proxy_url(s: &str) -> Option<ProxyCfg> {
    let (scheme, rest) = s.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let kind = match scheme.as_str() {
        "socks5" | "socks5h" | "socks" => ProxyKind::Socks5,
        "http" | "https" => ProxyKind::Http,
        _ => return None,
    };
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    let (creds, hostport) = match rest.rsplit_once('@') {
        Some((c, h)) => (Some(c), h),
        None => (None, rest),
    };
    let (host, port) = hostport.rsplit_once(':')?;
    if host.is_empty() || host.contains('/') {
        return None;
    }
    let port: u16 = port.parse().ok()?;
    let (username, password) = match creds {
        Some(c) => match c.split_once(':') {
            Some((u, p)) => (Some(percent_decode(u)), Some(percent_decode(p))),
            None => (Some(percent_decode(c)), None),
        },
        None => (None, None),
    };
    Some(ProxyCfg {
        kind,
        host: host.to_string(),
        port,
        username: username.filter(|s| !s.is_empty()),
        password: password.filter(|s| !s.is_empty()),
        tls: scheme == "https",
    })
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 渠道 `path` 锁：必须是站内路径，不能是完整 URL。
pub fn normalize_channel_path(v: Option<&Value>) -> Option<String> {
    let s = v.and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    if s.is_empty() {
        return None;
    }
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return None;
    }
    if s.starts_with('/') {
        Some(s)
    } else {
        Some(format!("/{s}"))
    }
}

fn normalize_channel(ch: &Value, index: usize) -> Result<Value, String> {
    let Some(o) = ch.as_object() else {
        return Err("not an object".to_string());
    };
    let kind = o
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !matches!(kind.as_str(), "openai" | "gemini" | "claude") {
        return Err(format!("invalid type {kind:?}"));
    }
    let base_url = o.get("baseUrl").and_then(|v| v.as_str()).unwrap_or("");
    if base_url.is_empty() {
        return Err("missing baseUrl".to_string());
    }
    let base_url = base_url.trim_end_matches('/').to_string();

    let mut out = Map::new();
    let name = {
        let n = o.get("name").and_then(|v| v.as_str()).unwrap_or("");
        if n.is_empty() {
            format!("channel-{index}")
        } else {
            n.to_string()
        }
    };
    out.insert("name".into(), Value::String(name));
    out.insert("type".into(), Value::String(kind));
    out.insert("baseUrl".into(), Value::String(base_url));
    out.insert(
        "path".into(),
        match normalize_channel_path(o.get("path")) {
            Some(p) => Value::String(p),
            None => Value::Null,
        },
    );
    out.insert(
        "apiKey".into(),
        Value::String(
            o.get("apiKey")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
        ),
    );
    out.insert(
        "proxy".into(),
        match o
            .get("proxy")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            Some(p) => Value::String(p.to_string()),
            None => Value::Null,
        },
    );
    out.insert("insecure".into(), Value::Bool(truthy(o.get("insecure"))));
    out.insert(
        "models".into(),
        match o.get("models") {
            Some(Value::Array(a)) => Value::Array(
                a.iter()
                    .map(|m| Value::String(value_to_string(m)))
                    .collect(),
            ),
            _ => Value::Null,
        },
    );
    out.insert(
        "modelMap".into(),
        match o.get("modelMap") {
            Some(v) if v.is_object() => v.clone(),
            _ => Value::Null,
        },
    );
    out.insert("default".into(), Value::Bool(truthy(o.get("default"))));
    out.insert(
        "delayMs".into(),
        json_num(num_or(o.get("delayMs"), 0.0).max(0.0)),
    );
    for field in ["lockAt", "lockUntil"] {
        let v = num_or(o.get(field), 0.0);
        out.insert(
            field.into(),
            if v > 0.0 { json_num(v) } else { Value::Null },
        );
    }
    match o.get("useResponses") {
        None => {}
        Some(v) => {
            out.insert("useResponses".into(), Value::Bool(truthy(Some(v))));
        }
    }
    out.insert("probe".into(), Value::Bool(truthy(o.get("probe"))));
    out.insert(
        "addUsage".into(),
        Value::Bool(
            o.get("addUsage")
                .map(|v| v != &Value::Bool(false))
                .unwrap_or(true),
        ),
    );
    out.insert(
        "anthropicVersion".into(),
        opt_string(o.get("anthropicVersion")),
    );
    for field in ["balanceUrl", "balancePath", "balanceUnit"] {
        out.insert(field.into(), opt_string(o.get(field)));
    }
    out.insert(
        "warnBelow".into(),
        match o.get("warnBelow") {
            None | Some(Value::Null) => Value::Null,
            Some(Value::String(s)) if s.is_empty() => Value::Null,
            Some(Value::String(s)) => Value::String(s.clone()),
            Some(v) => Value::String(v.to_string()),
        },
    );
    if let Some(v) = o.get("paramOverride") {
        out.insert("paramOverride".into(), v.clone());
    }
    Ok(Value::Object(out))
}

// ---------- 小工具 ----------

fn ensure_obj<'a>(root: &'a mut Map<String, Value>, key: &str) -> &'a mut Map<String, Value> {
    let needs_init = !root.get(key).map(|v| v.is_object()).unwrap_or(false);
    if needs_init {
        root.insert(key.to_string(), Value::Object(Map::new()));
    }
    root.get_mut(key)
        .and_then(|v| v.as_object_mut())
        .expect("just ensured")
}

fn json_num(n: f64) -> Value {
    if n.is_finite() && n.fract() == 0.0 && n.abs() < 9.0e15 {
        Value::Number(serde_json::Number::from(n as i64))
    } else if n.is_finite() {
        serde_json::Number::from_f64(n)
            .map(Value::Number)
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    }
}

/// JS 的 `Number(v)`：字符串按数值解析，bool 是 0/1，其余 `None`。
fn js_number(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                Some(0.0)
            } else {
                t.parse::<f64>().ok().filter(|n| n.is_finite())
            }
        }
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::Null => Some(0.0),
        _ => None,
    }
}

/// JS 的 `Number(x) || def`。
fn num_or(v: Option<&Value>, def: f64) -> f64 {
    match v.and_then(js_number) {
        Some(n) if n != 0.0 && n.is_finite() => n,
        _ => def,
    }
}

fn clamp_int(v: Option<&Value>, lo: f64, hi: f64) -> i64 {
    let n = v.and_then(js_number).unwrap_or(0.0);
    let n = if n.is_finite() { n } else { 0.0 };
    n.floor().clamp(lo, hi) as i64
}

fn clamp_int_range(v: Option<&Value>, lo: f64, hi: f64, def: f64) -> i64 {
    let n = v.and_then(js_number).unwrap_or(0.0);
    if n <= 0.0 {
        return def as i64;
    }
    n.round().clamp(lo, hi) as i64
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn str_or(v: Option<&Value>, def: &str) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => def.to_string(),
    }
}

fn opt_string(v: Option<&Value>) -> Value {
    match v.and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        Some(s) => Value::String(s.to_string()),
        None => Value::Null,
    }
}

fn value_to_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// `permissions.list` 的移植：转字符串、去首尾空白、丢空项，再截断到上限。
fn clean_list(v: Option<&Value>, cap: usize) -> Vec<String> {
    let Some(Value::Array(a)) = v else {
        return Vec::new();
    };
    a.iter()
        .map(value_to_string)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .take(cap)
        .collect()
}

/// `mdns.sanitizeName` 的移植。
pub fn sanitize_mdns_name(input: &str) -> String {
    let mut s = input.trim().to_ascii_lowercase();
    if let Some(stripped) = s.strip_suffix(".local") {
        s = stripped.to_string();
    } else if let Some(stripped) = s.strip_suffix(".local.") {
        s = stripped.to_string();
    }
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' {
            out.push(ch);
        } else {
            out.push('-');
        }
    }
    while out.contains("--") {
        out = out.replace("--", "-");
    }
    let out = out.trim_matches('-').to_string();
    if out.len() > 40 {
        out[..40].trim_end_matches('-').to_string()
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn doc(text: &str) -> (ConfigDoc, NormalizeReport) {
        ConfigDoc::from_json(text).expect("parse")
    }

    #[test]
    fn rejects_non_object_and_malformed_json() {
        assert!(matches!(
            ConfigDoc::from_json("[]"),
            Err(ConfigError::Json(_))
        ));
        assert!(matches!(
            ConfigDoc::from_json("{oops"),
            Err(ConfigError::Json(_))
        ));
    }

    #[test]
    fn applies_listen_and_limit_defaults() {
        let (d, _) = doc("{}");
        let l = d.listen();
        assert_eq!(l.host, "0.0.0.0");
        assert_eq!(l.port, 16384);
        let v = d.value();
        assert_eq!(v["maxBodyBytes"].as_i64(), Some(64 * 1024 * 1024));
        assert_eq!(v["connectTimeout"].as_i64(), Some(15000));
        assert_eq!(v["responseTimeout"].as_i64(), Some(180000));
        assert_eq!(v["connRetry"].as_i64(), Some(2));
        assert_eq!(v["cors"], json!(true));
        assert_eq!(v["keyLength"].as_i64(), Some(24));
    }

    #[test]
    fn zero_port_falls_back_to_default() {
        let (d, _) = doc(r#"{"listen":{"port":0}}"#);
        assert_eq!(d.listen().port, 16384);
        let (d, _) = doc(r#"{"listen":{"port":"8080"}}"#);
        assert_eq!(d.listen().port, 8080);
    }

    #[test]
    fn migrates_admin_key_and_drops_removed_tables() {
        let (d, rep) = doc(
            r#"{"adminKey":"abc","users":[1],"registration":{},"webTokenPrev":"x","webTokenPrevUntil":1,"openaiExtras":true}"#,
        );
        assert_eq!(d.web_token(), "abc");
        let v = d.value();
        for gone in [
            "adminKey",
            "users",
            "registration",
            "webTokenPrev",
            "openaiExtras",
        ] {
            assert!(v.get(gone).is_none(), "{gone} must be removed");
        }
        assert!(rep.warnings.iter().any(|w| w.contains("adminKey")));
    }

    #[test]
    fn existing_web_token_wins_over_admin_key() {
        let (d, _) = doc(r#"{"adminKey":"old","webToken":"new"}"#);
        assert_eq!(d.web_token(), "new");
    }

    #[test]
    fn normalizes_channels_and_skips_invalid_ones() {
        let (d, rep) = doc(r#"{"channels":[
                {"type":"openai","baseUrl":"https://a.example///","apiKey":"k1","models":["m1"],"default":true},
                {"type":"bogus","baseUrl":"https://b.example"},
                {"type":"claude","name":"C"},
                {"type":"gemini","baseUrl":"https://g.example","path":"v1beta","modelMap":["not","object"]}
            ]}"#);
        let ch = d.channels();
        assert_eq!(ch.len(), 2, "two of four must survive");
        assert_eq!(ch[0].name, "channel-1");
        assert_eq!(ch[0].base_url, "https://a.example");
        assert!(ch[0].default);
        assert_eq!(ch[0].models.as_deref(), Some(&["m1".to_string()][..]));
        assert_eq!(ch[1].base_url, "https://g.example");
        assert_eq!(ch[1].path.as_deref(), Some("/v1beta"));
        assert!(ch[1].model_map.is_none(), "array modelMap must become null");
        assert_eq!(rep.skipped_channels.len(), 2);
        assert!(rep.skipped_channels[0].contains("bogus"));
        assert!(rep.skipped_channels[1].contains("baseUrl"));
    }

    #[test]
    fn channel_path_must_be_a_site_path() {
        assert_eq!(normalize_channel_path(Some(&json!(""))), None);
        assert_eq!(normalize_channel_path(Some(&json!("  "))), None);
        assert_eq!(
            normalize_channel_path(Some(&json!("/v1"))),
            Some("/v1".to_string())
        );
        assert_eq!(
            normalize_channel_path(Some(&json!("v1"))),
            Some("/v1".to_string())
        );
        assert_eq!(normalize_channel_path(Some(&json!("https://evil/x"))), None);
        assert_eq!(normalize_channel_path(Some(&json!("HTTP://evil"))), None);
        assert_eq!(normalize_channel_path(None), None);
    }

    #[test]
    fn parses_proxy_urls() {
        let p = normalize_proxy(&json!("socks5://u:p%40ss@127.0.0.1:1080")).expect("socks");
        assert_eq!(p.kind, ProxyKind::Socks5);
        assert_eq!(p.host, "127.0.0.1");
        assert_eq!(p.port, 1080);
        assert_eq!(p.username.as_deref(), Some("u"));
        assert_eq!(p.password.as_deref(), Some("p@ss"));
        assert!(!p.tls);
        assert!(!p.is_downgraded());

        let h = normalize_proxy(&json!("https://h.example:3128")).expect("http");
        assert_eq!(h.kind, ProxyKind::Http);
        assert!(h.tls, "https:// 的原始 scheme 必须留下来");
        assert!(h.is_downgraded(), "https:// 代理不能悄悄当明文用");

        assert!(normalize_proxy(&json!("ftp://h:1")).is_none());
        assert!(normalize_proxy(&json!("socks5://h")).is_none());
        assert!(normalize_proxy(&json!(42)).is_none());
        assert!(normalize_proxy(&json!(null)).is_none());
    }

    #[test]
    fn normalizes_proxy_objects() {
        let p = normalize_proxy(&json!({
            "type": "SOCKS5H", "host": "h", "port": "1080", "username": "u", "password": ""
        }))
        .expect("ok");
        assert_eq!(p.kind, ProxyKind::Socks5);
        assert_eq!(p.port, 1080);
        assert_eq!(p.username.as_deref(), Some("u"));
        assert_eq!(p.password, None, "empty password is dropped");

        assert!(normalize_proxy(&json!({"type":"http","host":"","port":1})).is_none());
        assert!(normalize_proxy(&json!({"type":"http","host":"h","port":0})).is_none());
    }

    #[test]
    fn invalid_proxies_are_dropped_from_the_config() {
        let (d, rep) = doc(r#"{"proxies":{"good":"http://h:8080","bad":"ftp://h:1"}}"#);
        assert_eq!(d.proxies().len(), 1);
        assert_eq!(rep.skipped_proxies, vec!["bad".to_string()]);
        assert!(d.value()["proxies"].get("bad").is_none());
    }

    #[test]
    fn clamps_key_limits_and_drops_keyless_entries() {
        let (d, _) = doc(
            r#"{"apiKeys":[{"key":"k","rpm":-5,"tpm":2000000000,"models":[" a ","","b"]},{"name":"no-key"}]}"#,
        );
        let keys = d.value()["apiKeys"].as_array().expect("array");
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0]["rpm"].as_i64(), Some(0));
        assert_eq!(keys[0]["tpm"].as_i64(), Some(1_000_000_000));
        assert_eq!(keys[0]["models"], json!(["a", "b"]));
    }

    #[test]
    fn whitelists_are_capped_at_two_hundred_entries() {
        let many: Vec<String> = (0..250).map(|i| format!("\"m{i}\"")).collect();
        let text = format!(
            r#"{{"apiKeys":[{{"key":"k","models":[{}]}}]}}"#,
            many.join(",")
        );
        let (d, _) = doc(&text);
        let keys = d.value()["apiKeys"].as_array().expect("array");
        assert_eq!(keys[0]["models"].as_array().map(Vec::len), Some(200));
    }

    #[test]
    fn clamps_log_sizes() {
        let (d, _) = doc(r#"{"log":{"maxBytes":1,"bufferBytes":999999999}}"#);
        let v = d.value();
        assert_eq!(v["log"]["maxBytes"].as_i64(), Some(32 * 1024));
        assert_eq!(
            v["log"]["bufferBytes"].as_i64(),
            Some(32 * 1024),
            "buffer never exceeds maxBytes"
        );
    }

    #[test]
    fn clamps_key_length_and_breaker_defaults() {
        let (d, _) = doc(r#"{"keyLength":999,"breaker":{"enable":true}}"#);
        let v = d.value();
        assert_eq!(v["keyLength"].as_i64(), Some(128));
        assert_eq!(v["breaker"]["threshold"].as_i64(), Some(3));
        assert_eq!(v["breaker"]["windowSec"].as_i64(), Some(60));
        assert_eq!(v["breaker"]["cooldownSec"].as_i64(), Some(120));
        assert_eq!(v["breaker"]["enable"], json!(true));
    }

    #[test]
    fn sanitizes_mdns_names() {
        assert_eq!(sanitize_mdns_name("My Box.local"), "my-box");
        assert_eq!(sanitize_mdns_name("  --a--b--  "), "a-b");
        assert_eq!(sanitize_mdns_name("水妖"), "");
        let (d, _) = doc(r#"{"mdns":{"name":"水妖"}}"#);
        assert_eq!(d.value()["mdns"]["name"], json!("openagw"));
    }

    #[test]
    fn tls_defaults_and_legacy_port_removal() {
        let (d, _) = doc(r#"{"tls":{"enable":true,"port":8443}}"#);
        let t = d.tls();
        assert!(t.enable);
        assert_eq!(t.cert, "cert.pem");
        assert_eq!(t.key, "key.pem");
        assert!(d.value()["tls"].get("port").is_none());
        assert!(d.tls_settings().enable);
    }

    #[test]
    fn legacy_listen_tls_is_promoted() {
        let (d, _) = doc(r#"{"listen":{"port":1,"tls":{"enable":true}}}"#);
        assert!(d.tls().enable);
    }

    #[test]
    fn disabled_tls_yields_disabled_settings() {
        let (d, _) = doc("{}");
        assert!(!d.tls_settings().enable);
    }

    #[test]
    fn seeds_balance_fx_base_rate() {
        let (d, _) = doc(r#"{"balanceFx":{"base":"USD","rates":{"CNY":0.14}}}"#);
        let v = d.value();
        assert_eq!(v["balanceFx"]["base"], json!("USD"));
        assert_eq!(v["balanceFx"]["rates"]["USD"], json!(1));
        assert_eq!(v["balanceFx"]["rates"]["CNY"], json!(0.14));
    }

    #[test]
    fn keeps_unknown_fields() {
        let (d, _) = doc(r#"{"futureFeature":{"x":1},"channels":[]}"#);
        assert_eq!(d.value()["futureFeature"]["x"], json!(1));
    }

    #[test]
    fn pretty_output_round_trips() {
        let (d, _) = doc(r#"{"channels":[{"type":"openai","baseUrl":"https://a"}]}"#);
        let text = d.to_pretty();
        let (d2, _) = ConfigDoc::from_json(&text).expect("reparse");
        assert_eq!(d2.channels().len(), 1);
        assert_eq!(d2.channels()[0].base_url, "https://a");
    }

    #[test]
    fn encrypted_config_without_passphrase_is_locked() {
        let dir = std::env::temp_dir().join(format!("agw-cfg-lock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let file = dir.join("config.json");
        let enc = crate::crypto::encrypt_text(r#"{"listen":{"port":1234}}"#, "pw").expect("enc");
        std::fs::write(&file, enc).expect("write");

        assert!(matches!(
            ConfigDoc::from_file(&file, None),
            Err(ConfigError::Locked)
        ));
        let (d, _) = ConfigDoc::from_file(&file, Some("pw")).expect("decrypt");
        assert_eq!(d.listen().port, 1234);
        assert!(d.source().is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
