//! Endpoint completion — `../endpoints.js` ported verbatim.
//!
//! A client whose base URL stops at the host (`http://127.0.0.1:16384` with no `/v1`) still
//! reaches the same endpoints. This is a *shape list*, not "prefix everything": the closed
//! prefixes (`/health`, `/status`, `/admin`, …) are absent, so completion can never re-open a
//! route the public whitelist closed. Every rewrite is proposed and only accepted when it lands
//! on a real endpoint.

pub const EXACT: &[&str] = &[
    "/chat/completions",
    "/completions",
    "/messages",
    "/responses",
    "/embeddings",
    "/moderations",
    "/models",
    "/images/generations",
    "/images/edits",
    "/images/variations",
    "/audio/speech",
    "/audio/transcriptions",
    "/audio/translations",
    "/files",
    "/batches",
    "/vector_stores",
    "/uploads",
    "/fine_tuning/jobs",
    "/assistants",
    "/threads",
    "/evals",
    "/containers",
    "/branches",
];

pub const PREFIXES: &[&str] = &[
    "/models/",
    "/messages/",
    "/responses/",
    "/images/",
    "/audio/",
    "/files/",
    "/batches/",
    "/vector_stores/",
    "/uploads/",
    "/fine_tuning/",
    "/assistants/",
    "/threads/",
    "/evals/",
    "/containers/",
];

/// Is `q` a real endpoint once a `/v1` | `/v1beta` | `/v1alpha` prefix is stripped?
pub fn is_known_endpoint(q: &str) -> bool {
    let rest = strip_version(q);
    match rest {
        Some(rest) => EXACT.contains(&rest) || PREFIXES.iter().any(|p| rest.starts_with(p)),
        None => false,
    }
}

fn strip_version(q: &str) -> Option<&str> {
    for v in ["/v1beta", "/v1alpha", "/v1"] {
        if let Some(rest) = q.strip_prefix(v) {
            if rest.starts_with('/') {
                return Some(rest);
            }
        }
    }
    None
}

fn collapse_slashes(p: &str) -> String {
    let mut out = String::with_capacity(p.len());
    let mut prev_slash = false;
    for c in p.chars() {
        if c == '/' {
            if prev_slash {
                continue;
            }
            prev_slash = true;
        } else {
            prev_slash = false;
        }
        out.push(c);
    }
    out
}

/// `/v1/v1/chat/completions` → `/v1/chat/completions` (only for known version tokens).
fn dedup_version(p: &str) -> Option<String> {
    for v in ["/v1beta", "/v1alpha", "/v1"] {
        if let Some(rest) = p.strip_prefix(v) {
            if rest.starts_with(v) {
                let mut cut = 0;
                while rest[cut..].starts_with(v) {
                    cut += v.len();
                }
                let mut out = p.to_string();
                out.replace_range(v.len()..v.len() + cut, "");
                return Some(out);
            }
        }
    }
    None
}

pub fn complete_path(p: &str) -> String {
    if p.len() < 2 || !p.starts_with('/') {
        return p.to_string();
    }
    let slash = collapse_slashes(p);
    let trimmed = slash.trim_end_matches('/');
    let trimmed = if trimmed.is_empty() { "/" } else { trimmed };

    let mut candidates: Vec<String> = Vec::new();
    if slash != p {
        candidates.push(slash.clone());
    }
    if trimmed != slash {
        candidates.push(trimmed.to_string());
    }

    let bases: Vec<String> =
        if trimmed == slash { vec![slash.clone()] } else { vec![trimmed.to_string(), slash.clone()] };
    for base in bases {
        let dedup = dedup_version(&base).unwrap_or_else(|| base.clone());
        if dedup != base && dedup != slash {
            candidates.push(dedup.clone());
        }
        if EXACT.contains(&dedup.as_str()) || PREFIXES.iter().any(|pre| dedup.starts_with(pre)) {
            candidates.push(format!("/v1{dedup}"));
        }
    }

    for q in candidates {
        if is_known_endpoint(&q) {
            return q;
        }
    }
    p.to_string()
}

/// First segments that can only ever be an API endpoint, never an instance name.
pub fn is_endpoint_head(seg: &str) -> bool {
    EXACT.iter().chain(PREFIXES.iter()).any(|e| e.split('/').nth(1) == Some(seg))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_base_url_is_completed() {
        assert_eq!(complete_path("/chat/completions"), "/v1/chat/completions");
        assert_eq!(complete_path("/models"), "/v1/models");
        assert_eq!(complete_path("/messages"), "/v1/messages");
    }

    #[test]
    fn completion_is_idempotent() {
        assert_eq!(complete_path("/v1/chat/completions"), "/v1/chat/completions");
    }

    #[test]
    fn doubled_version_collapses() {
        assert_eq!(complete_path("/v1/v1/chat/completions"), "/v1/chat/completions");
        assert_eq!(complete_path("/v1beta/v1beta/models/x:generateContent"), "/v1beta/models/x:generateContent");
    }

    #[test]
    fn closed_paths_stay_closed() {
        assert_eq!(complete_path("/health"), "/health");
        assert_eq!(complete_path("/status"), "/status");
        assert_eq!(complete_path("/admin"), "/admin");
        assert_eq!(complete_path("/balance"), "/balance");
    }

    #[test]
    fn passthrough_paths_are_not_rewritten() {
        assert_eq!(complete_path("/v1//foo"), "/v1//foo");
        assert_eq!(complete_path("/v1/v1/health"), "/v1/v1/health");
    }

    #[test]
    fn endpoint_heads_are_recognised() {
        assert!(is_endpoint_head("chat"));
        assert!(is_endpoint_head("models"));
        assert!(!is_endpoint_head("health"));
    }
}
