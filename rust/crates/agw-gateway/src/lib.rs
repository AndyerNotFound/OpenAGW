//! `agw-gateway` — the HTTP surface of the Rust OpenAGW.
//!
//! Request path (same order as `server.js`, because the order is the security model):
//! endpoint completion → public whitelist → dialect dispatch → auth → routing → upstream with
//! failover → passthrough or conversion → the client's own dialect.
//!
//! What is deliberately not here yet, and is listed in `docs/PORT-PLAN.md` instead of being
//! half-implemented: the multi-instance pool, the admin panel, plugins, mDNS, config
//! encryption, records and rate limiting.

pub mod auth;
pub mod endpoints;
pub mod errors;
pub mod handlers;
pub mod log;
pub mod route;
pub mod server;
pub mod state;
pub mod upstream;

use bytes::Bytes;
use http_body_util::combinators::UnsyncBoxBody;

pub use state::Gateway;

pub type Resp = hyper::Response<UnsyncBoxBody<Bytes, std::io::Error>>;
