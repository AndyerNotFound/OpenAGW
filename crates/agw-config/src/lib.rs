//! `agw-config` — 配置层的两条硬约束。
//!
//! * [`crypto`]：`AGWENC1:` 加密格式的读写，与 `crypt.js` 逐字节兼容。
//!   密钥派生参数、字段顺序、base64 形态都是**契约**，改了旧配置就打不开；
//! * [`tls`]：TLS 启动策略。证书不可用就是启动失败，绝不降级成明文。
//!
//! 这一层不做 HTTP，也不读环境变量。谁来决定"用哪个文件"由调用方负责，
//! 这里只回答"这份材料能不能用、用不了该怎么死"。

pub mod crypto;
pub mod model;
pub mod tls;

pub use crypto::{
    CryptoError, MAGIC, decrypt_text, derive_key, encrypt_text, encrypt_text_with, is_enc_text,
};
pub use model::{
    Channel, ConfigDoc, ConfigError, Listen, NormalizeReport, ProxyCfg, ProxyKind, TlsView,
    normalize_channel_path, normalize_proxy, sanitize_mdns_name,
};
pub use tls::{TlsError, TlsMaterial, TlsSettings, TlsStartup, resolve_tls};
