//! Card-key authentication — `checkAuth` / `keyCardError` in `../router.js`.
//!
//! Four ways to present a key, in the order the Node code reads them: `Authorization: Bearer`,
//! `x-api-key`, `x-goog-api-key`, then `?key=`. There is no `sk-` prefix requirement — any
//! string that matches a card works, which is what lets Claude's `x-api-key` and Gemini's
//! `x-goog-api-key` SDKs talk to the same gateway unchanged.
//!
//! Quota exhaustion answers **429**, not 402: the Node code does `{status: 429}` and SDKs retry
//! differently on the two.

use hyper::HeaderMap;
use serde_json::Value;

use agw_config::{ApiKey, Config};

#[derive(Debug, Clone)]
pub struct Authed {
    pub key: ApiKey,
}

#[derive(Debug, Clone)]
pub struct AuthError {
    pub status: u16,
    pub message: String,
}

pub fn check_auth(cfg: &Config, headers: &HeaderMap, query_key: Option<&str>) -> Result<Authed, AuthError> {
    let presented = presented_token(headers, query_key);
    let Some(token) = presented else {
        return Err(AuthError { status: 401, message: "invalid key".to_string() });
    };

    let keys = cfg.api_keys();
    let Some(key) = keys.into_iter().find(|k| k.key == token) else {
        return Err(AuthError { status: 401, message: "invalid key".to_string() });
    };

    if let Some((status, message)) = card_error(&key) {
        return Err(AuthError { status, message });
    }
    Ok(Authed { key })
}

pub fn presented_token(headers: &HeaderMap, query_key: Option<&str>) -> Option<String> {
    if let Some(auth) = headers.get(hyper::header::AUTHORIZATION).and_then(|v| v.to_str().ok()) {
        if let Some(rest) = auth.strip_prefix("Bearer ") {
            let t = rest.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    for name in ["x-api-key", "x-goog-api-key"] {
        if let Some(v) = headers.get(name).and_then(|v| v.to_str().ok()) {
            let t = v.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    query_key.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

fn card_error(key: &ApiKey) -> Option<(u16, String)> {
    if !key.enable {
        return Some((401, "key 已禁用".to_string()));
    }
    if !key.expires_at.trim().is_empty() {
        if let Some(ms) = parse_iso_ms(&key.expires_at) {
            if ms < crate::state::now_ms() {
                return Some((401, format!("key 已过期 ({})", key.expires_at)));
            }
        }
    }
    if key.quota_tokens > 0 && key.used_tokens >= key.quota_tokens {
        return Some((429, format!("额度已用尽 ({}/{} tokens)", key.used_tokens, key.quota_tokens)));
    }
    None
}

/// `new Date(str).getTime()` for the ISO-8601 forms a config can realistically hold.
/// Unparsable text is treated as "no expiry", exactly like `isNaN(t)` does in the Node code.
pub fn parse_iso_ms(s: &str) -> Option<i64> {
    let s = s.trim();
    let (date, rest) = s.split_once('T').or_else(|| s.split_once(' '))?;
    let mut parts = date.split('-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: i64 = parts.next()?.parse().ok()?;
    let day: i64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }

    let (time, offset_minutes) = match rest.rfind(['+', '-']) {
        Some(idx) if idx > 0 => {
            let (t, off) = rest.split_at(idx);
            let sign = if off.starts_with('-') { -1 } else { 1 };
            let off = &off[1..];
            let (hh, mm) = off.split_once(':').unwrap_or((off, "0"));
            let hh: i64 = hh.parse().ok()?;
            let mm: i64 = mm.parse().ok()?;
            (t, sign * (hh * 60 + mm))
        }
        _ => (rest, 0),
    };
    let time = time.trim_end_matches(['Z', 'z']);
    let mut tp = time.split(':');
    let hour: i64 = tp.next()?.parse().ok()?;
    let minute: i64 = tp.next()?.parse().ok()?;
    let sec_part = tp.next().unwrap_or("0");
    let (sec, frac_ms) = match sec_part.split_once('.') {
        Some((s, f)) => {
            let s: i64 = s.parse().ok()?;
            let digits: String = f.chars().take(3).collect();
            let pad = format!("{digits:0<3}");
            (s, pad.parse::<i64>().ok()?)
        }
        None => (sec_part.parse().ok()?, 0),
    };
    if hour > 23 || minute > 59 || sec > 60 {
        return None;
    }

    let days = days_from_civil(year, month, day);
    let ms = days * 86_400_000 + hour * 3_600_000 + minute * 60_000 + sec * 1000 + frac_ms;
    Some(ms - offset_minutes * 60_000)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Whitelist matching with `*`, shared by model / channel / branch checks.
pub fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p = pattern.to_ascii_lowercase();
    let t = text.to_ascii_lowercase();
    let (pb, tb) = (p.as_bytes(), t.as_bytes());
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);
    while ti < tb.len() {
        if pi < pb.len() && (pb[pi] == tb[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pb.len() && pb[pi] == b'*' {
            star = pi;
            mark = ti;
            pi += 1;
        } else if star != usize::MAX {
            pi = star + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < pb.len() && pb[pi] == b'*' {
        pi += 1;
    }
    pi == pb.len()
}

/// `permissions.allows`: an empty whitelist means "no restriction".
pub fn allows(patterns: &[String], name: &str) -> bool {
    if patterns.is_empty() {
        return true;
    }
    if name.is_empty() {
        return false;
    }
    patterns.iter().any(|p| p == name || (p.contains('*') && wildcard_match(p, name)))
}

pub fn allows_model(key: &ApiKey, names: &[&str]) -> bool {
    if key.models.is_empty() {
        return true;
    }
    names.iter().any(|n| !n.is_empty() && allows(&key.models, n))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyper::HeaderMap;
    use serde_json::json;

    fn cfg_with(keys: Value) -> Config {
        Config::from_value(json!({"apiKeys": keys}), std::path::PathBuf::from("/tmp/config.json"))
    }

    #[test]
    fn bearer_and_x_api_key_are_both_accepted() {
        let cfg = cfg_with(json!([{"key":"sk-a","name":"a"}]));
        let mut h = HeaderMap::new();
        h.insert("x-api-key", "sk-a".parse().unwrap());
        assert!(check_auth(&cfg, &h, None).is_ok());

        let mut h = HeaderMap::new();
        h.insert("authorization", "Bearer sk-a".parse().unwrap());
        assert!(check_auth(&cfg, &h, None).is_ok());
    }

    #[test]
    fn missing_key_is_401() {
        let cfg = cfg_with(json!([{"key":"sk-a"}]));
        let err = check_auth(&cfg, &HeaderMap::new(), None).unwrap_err();
        assert_eq!(err.status, 401);
    }

    #[test]
    fn quota_exhaustion_is_429() {
        let cfg = cfg_with(json!([{"key":"sk-a","quotaTokens":10,"usedTokens":10}]));
        let mut h = HeaderMap::new();
        h.insert("x-api-key", "sk-a".parse().unwrap());
        assert_eq!(check_auth(&cfg, &h, None).unwrap_err().status, 429);
    }

    #[test]
    fn disabled_key_is_401() {
        let cfg = cfg_with(json!([{"key":"sk-a","enable":false}]));
        let mut h = HeaderMap::new();
        h.insert("x-api-key", "sk-a".parse().unwrap());
        assert_eq!(check_auth(&cfg, &h, None).unwrap_err().status, 401);
    }

    #[test]
    fn expires_at_is_parsed_like_javascript() {
        assert_eq!(parse_iso_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_iso_ms("2024-01-01T00:00:00.500Z"), Some(1_704_067_200_500));
        assert_eq!(parse_iso_ms("2024-01-01T08:00:00+08:00"), Some(1_704_067_200_000));
        assert_eq!(parse_iso_ms("not a date"), None);
    }

    #[test]
    fn wildcards_match_case_insensitively() {
        assert!(wildcard_match("ds-*", "DS-chat"));
        assert!(wildcard_match("*", "anything"));
        assert!(!wildcard_match("ds-*", "gpt-4"));
    }
}
