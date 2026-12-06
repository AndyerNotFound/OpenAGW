//! `agw-config` — the same `config.json` the Node gateway reads.
//!
//! The file is not modelled as a rigid struct on purpose. `config.js` parses it into a plain
//! object, normalises it in place and writes that same object back, so any field the gateway
//! has never heard of survives a round trip. Here the normalised [`serde_json::Value`] is the
//! source of truth, and typed views ([`Channel`], [`ApiKey`]) are built from it on demand.

pub mod defaults;
pub mod model;

pub use defaults::{apply_defaults, list_of, normalize_proxy};
pub use model::{ApiKey, Channel, Config, ProxySpec, TlsConfig};
