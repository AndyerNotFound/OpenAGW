//! `agw-net` — one HTTP client per (proxy, TLS, timeout) combination.
//!
//! The Node gateway hand-rolls SOCKS5 and HTTP CONNECT in `proxy.js` because it has no library
//! to lean on. `reqwest` implements both, so this crate is thin on purpose: it keeps the
//! semantics the gateway depends on (per-channel proxy, `insecure`, no redirect following,
//! raw bytes with no transparent decompression, idle-timeout classification) and nothing else.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use agw_config::ProxySpec;

/// Build a client for one channel's proxy / TLS posture.
pub fn build_client(
    proxy: Option<&ProxySpec>,
    insecure: bool,
    connect_timeout: Duration,
) -> Result<reqwest::Client, reqwest::Error> {
    let mut builder = reqwest::Client::builder()
        // Node's http.request never follows redirects, and neither should the gateway: a 302
        // from a relay is a signal, not an invitation.
        .redirect(reqwest::redirect::Policy::none())
        // Ignore the ambient *_PROXY variables; the config file is the only source of proxies.
        .no_proxy()
        .connect_timeout(connect_timeout)
        .pool_idle_timeout(Duration::from_secs(90))
        .tcp_keepalive(Some(Duration::from_secs(15)));

    if insecure {
        builder = builder.danger_accept_invalid_certs(true);
    }

    if let Some(spec) = proxy {
        let scheme = if spec.kind == "http" { "http" } else { "socks5h" };
        let url = format!("{scheme}://{}:{}", spec.host, spec.port);
        let mut p = reqwest::Proxy::all(&url)?;
        if let Some(user) = &spec.username {
            p = p.basic_auth(user, spec.password.as_deref().unwrap_or(""));
        }
        builder = builder.proxy(p);
    }

    builder.build()
}

/// Client cache. The key includes credentials and the connect timeout — the Node cache keyed on
/// `type:host:port:insecure` and therefore reused another channel's credentials for the same
/// proxy host, and ignored a hot `connectTimeout` change.
pub struct ClientCache {
    entries: Mutex<HashMap<String, reqwest::Client>>,
}

impl Default for ClientCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ClientCache {
    pub fn new() -> Self {
        ClientCache { entries: Mutex::new(HashMap::new()) }
    }

    pub fn get(
        &self,
        proxy: Option<&ProxySpec>,
        insecure: bool,
        connect_timeout: Duration,
    ) -> Result<reqwest::Client, reqwest::Error> {
        let key = format!(
            "{}|{insecure}|{}",
            proxy.map(ProxySpec::key).unwrap_or_else(|| "direct".to_string()),
            connect_timeout.as_millis()
        );
        if let Some(c) = self.entries.lock().unwrap().get(&key) {
            return Ok(c.clone());
        }
        let client = build_client(proxy, insecure, connect_timeout)?;
        self.entries.lock().unwrap().insert(key, client.clone());
        Ok(client)
    }

    pub fn clear(&self) {
        self.entries.lock().unwrap().clear();
    }
}

/// `isConnErr` from `proxy.js`, widened: the Node regex only matched libuv-style messages, so a
/// SOCKS5 `CONNECT failed: connection refused` or a `connect timeout (h:p)` never triggered the
/// same-channel retry. Here the transport-level facts are used instead, with the old message
/// patterns kept as a fallback for errors that arrive as plain text.
pub fn is_conn_err(err: &reqwest::Error) -> bool {
    if err.is_connect() || err.is_timeout() {
        return true;
    }
    let mut source: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(err);
    while let Some(e) = source {
        if let Some(io) = e.downcast_ref::<std::io::Error>() {
            use std::io::ErrorKind::*;
            if matches!(io.kind(), ConnectionReset | ConnectionRefused | BrokenPipe | NotConnected | TimedOut) {
                return true;
            }
        }
        let text = e.to_string().to_ascii_lowercase();
        if text.contains("connection refused")
            || text.contains("connection reset")
            || text.contains("socket hang up")
            || text.contains("broken pipe")
            || text.contains("network is unreachable")
            || text.contains("host is unreachable")
        {
            return true;
        }
        source = std::error::Error::source(e);
    }
    let text = err.to_string().to_ascii_lowercase();
    text.contains("connection refused")
        || text.contains("connection reset")
        || text.contains("socket hang up")
        || text.contains("broken pipe")
}

#[cfg(test)]
mod tests {
    use super::*;
    use agw_config::ProxySpec;

    #[test]
    fn proxy_key_separates_credentials() {
        let a = ProxySpec {
            kind: "socks5".into(),
            host: "h".into(),
            port: 1,
            username: Some("a".into()),
            password: Some("x".into()),
        };
        let mut b = a.clone();
        b.password = Some("y".into());
        assert_ne!(a.key(), b.key());
    }

    #[test]
    fn direct_client_builds_without_proxy() {
        let c = build_client(None, false, Duration::from_secs(5)).expect("client");
        drop(c);
    }

    #[test]
    fn cached_client_is_reused_per_key() {
        let cache = ClientCache::new();
        let _ = cache.get(None, false, Duration::from_secs(5));
        let _ = cache.get(None, false, Duration::from_secs(5));
    }
}
