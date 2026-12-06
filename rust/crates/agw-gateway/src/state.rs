//! Shared gateway state: the live config, round-robin counters, sticky channels and the
//! circuit breaker. All of it is process-local and mirrors the `_rr` / `_lastChan` /
//! `_breakerState` fields `../router.js` keeps on the config object.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use agw_config::Config;
use agw_net::ClientCache;

#[derive(Default, Debug, Clone)]
pub struct BreakerState {
    /// Failure timestamps (epoch ms).
    pub fails: Vec<i64>,
    /// Cooldown end; 0 = closed.
    pub until: i64,
}

pub struct Gateway {
    pub cfg: RwLock<std::sync::Arc<Config>>,
    rr: Mutex<HashMap<String, usize>>,
    sticky: Mutex<HashMap<String, String>>,
    breaker: Mutex<HashMap<String, BreakerState>>,
    pub clients: ClientCache,
}

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

static JITTER: AtomicU64 = AtomicU64::new(0x2545_F491_4F6C_DD1D);

/// Cheap xorshift: `routeRandom` needs an offset, not a CSPRNG.
pub fn pseudo_random(n: usize) -> usize {
    if n == 0 {
        return 0;
    }
    let mut x = JITTER.load(Ordering::Relaxed);
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    JITTER.store(x, Ordering::Relaxed);
    (x % n as u64) as usize
}

impl Gateway {
    pub fn new(cfg: std::sync::Arc<Config>) -> Self {
        Gateway {
            cfg: RwLock::new(cfg),
            rr: Mutex::new(HashMap::new()),
            sticky: Mutex::new(HashMap::new()),
            breaker: Mutex::new(HashMap::new()),
            clients: ClientCache::new(),
        }
    }

    pub fn config(&self) -> std::sync::Arc<Config> {
        self.cfg.read().unwrap().clone()
    }

    pub fn replace_config(&self, cfg: std::sync::Arc<Config>) {
        *self.cfg.write().unwrap() = cfg;
        self.clients.clear();
    }

    /// Round-robin start offset for a model: increment first, then use (the Node order).
    pub fn next_rr(&self, model: &str, len: usize) -> usize {
        if len == 0 {
            return 0;
        }
        let key = if model.is_empty() { "__nomodel__".to_string() } else { model.to_string() };
        let mut map = self.rr.lock().unwrap();
        let slot = map.entry(key).or_insert(0);
        *slot = (*slot + 1) % len;
        *slot
    }

    pub fn sticky_for(&self, key: &str) -> Option<String> {
        self.sticky.lock().unwrap().get(key).cloned()
    }

    pub fn remember_sticky(&self, key: String, channel: String) {
        let mut map = self.sticky.lock().unwrap();
        if map.len() > 512 {
            map.clear();
        }
        map.insert(key, channel);
    }

    pub fn broken(&self, name: &str, now: i64) -> bool {
        self.breaker.lock().unwrap().get(name).map(|s| s.until > 0 && now < s.until).unwrap_or(false)
    }

    /// Record a failure; trip when `threshold` failures land inside `windowSec`.
    pub fn breaker_fail(&self, cfg: &Config, name: &str) {
        if !breaker_enabled(cfg) {
            return;
        }
        let now = now_ms();
        let threshold = breaker_num(cfg, "threshold", 3);
        let window = breaker_num(cfg, "windowSec", 60) * 1000;
        let cooldown = breaker_num(cfg, "cooldownSec", 120) * 1000;

        let mut map = self.breaker.lock().unwrap();
        let state = map.entry(name.to_string()).or_default();
        state.fails.push(now);
        let cap = (threshold * 3) as usize;
        if state.fails.len() > cap {
            let keep_from = state.fails.len() - (threshold * 2) as usize;
            state.fails = state.fails.split_off(keep_from);
        }
        let recent = state.fails.iter().filter(|t| now - **t < window).count() as i64;
        if recent >= threshold && state.until <= now {
            state.until = now + cooldown;
        }
    }

    pub fn breaker_reset(&self, name: &str) {
        if let Some(s) = self.breaker.lock().unwrap().get_mut(name) {
            s.fails.clear();
        }
    }
}

fn breaker_enabled(cfg: &Config) -> bool {
    cfg.get("breaker").and_then(|b| b.get("enable")).and_then(serde_json::Value::as_bool).unwrap_or(false)
}

fn breaker_num(cfg: &Config, field: &str, default: i64) -> i64 {
    cfg.get("breaker")
        .and_then(|b| b.get(field))
        .and_then(serde_json::Value::as_i64)
        .filter(|n| *n > 0)
        .unwrap_or(default)
}
