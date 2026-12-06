//! Channel selection — `pickChannels` from `../router.js`.
//!
//! The order of the four steps is the semantics, not an implementation detail:
//! 1. drop locked and circuit-broken channels;
//! 2. a forced channel (header `x-agw-channel` or `forceChannel`) pins one source;
//! 3. otherwise collect every channel that serves the model — `modelMap` first, then `models` —
//!    without letting one channel's `modelMap` hit mask another channel's plain `models` entry;
//! 4. no hit at all falls back to `default` channels, then to every channel.
//!
//! Rotation is round-robin keyed by model (increment first, then use), or random when
//! `routeRandom` is on. Sticky preference moves the previously successful channel to the front
//! but never removes the others: a failing sticky channel still falls through.

use agw_config::{Channel, Config};

use crate::state::{now_ms, pseudo_random, Gateway};

#[derive(Clone, Debug)]
pub struct Candidate {
    pub channel: Channel,
    pub upstream_model: String,
}

pub fn pick_channels(
    cfg: &Config,
    gw: &Gateway,
    model: &str,
    force: Option<&str>,
    prefer: Option<&str>,
) -> Vec<Candidate> {
    let now = now_ms();
    let usable: Vec<Channel> =
        cfg.channels().into_iter().filter(|c| !c.locked(now) && !gw.broken(&c.name, now)).collect();

    if let Some(forced) = force.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(hit) = usable.iter().find(|c| c.name == forced) {
            return vec![Candidate { upstream_model: hit.upstream_model(model), channel: hit.clone() }];
        }
        crate::log::err(&format!("[route] 手动路由的渠道不存在, 退回自动匹配: {forced}"));
    }

    let mut candidates: Vec<Candidate> = Vec::new();

    if !model.is_empty() {
        // 1) exact hit in modelMap -> upstream model is the renamed one
        for ch in &usable {
            let hit = ch.model_map.as_ref().map(|m| m.contains_key(model)).unwrap_or(false);
            if hit {
                candidates.push(Candidate { upstream_model: ch.upstream_model(model), channel: ch.clone() });
            }
        }
        // 2) hit in the models list -> upstream model as-is; never double-add a channel
        for ch in &usable {
            if candidates.iter().any(|c| c.channel.name == ch.name) {
                continue;
            }
            if ch.models_include(model) {
                candidates.push(Candidate { upstream_model: model.to_string(), channel: ch.clone() });
            }
        }
    }

    if candidates.is_empty() {
        let defaults: Vec<&Channel> = usable.iter().filter(|c| c.default).collect();
        let pool: Vec<&Channel> = if defaults.is_empty() { usable.iter().collect() } else { defaults };
        for ch in pool {
            candidates.push(Candidate { upstream_model: model.to_string(), channel: ch.clone() });
        }
    }

    if candidates.is_empty() {
        return Vec::new();
    }

    let len = candidates.len();
    let rot = if cfg.bool_of("routeRandom") { pseudo_random(len) } else { gw.next_rr(model, len) };
    candidates.rotate_left(rot);

    if let Some(pref) = prefer {
        if let Some(idx) = candidates.iter().position(|c| c.channel.name == pref) {
            if idx > 0 {
                let c = candidates.remove(idx);
                candidates.insert(0, c);
            }
        }
    }
    candidates
}

/// `x-agw-channel` wins for this request; `forceChannel` is the instance-level default.
pub fn forced_channel(cfg: &Config, header: Option<&str>) -> Option<String> {
    if let Some(h) = header.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(h.to_string());
    }
    let f = cfg.str_of("forceChannel");
    if f.is_empty() {
        None
    } else {
        Some(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cfg_with(channels: serde_json::Value) -> (Gateway, Config) {
        let cfg = Config::from_value(
            json!({"channels": channels, "routeRandom": false}),
            std::path::PathBuf::from("/tmp/config.json"),
        );
        let gw = Gateway::new(std::sync::Arc::new(Config::from_value(
            json!({"channels": channels}),
            std::path::PathBuf::from("/tmp/config.json"),
        )));
        (gw, cfg)
    }

    #[test]
    fn every_serving_channel_is_a_candidate() {
        let (gw, cfg) = cfg_with(json!([
            {"name":"a","type":"openai","baseUrl":"https://a","apiKey":"k","models":["m"]},
            {"name":"b","type":"openai","baseUrl":"https://b","apiKey":"k","modelMap":{"m":"real-m"}},
            {"name":"c","type":"openai","baseUrl":"https://c","apiKey":"k","models":["other"]}
        ]));
        let picked = pick_channels(&cfg, &gw, "m", None, None);
        let names: Vec<&str> = picked.iter().map(|c| c.channel.name.as_str()).collect();
        assert_eq!(names.len(), 2);
        assert!(names.contains(&"a") && names.contains(&"b"));
        let b = picked.iter().find(|c| c.channel.name == "b").unwrap();
        assert_eq!(b.upstream_model, "real-m");
    }

    #[test]
    fn unknown_model_falls_back_to_default_channel() {
        let (gw, cfg) = cfg_with(json!([
            {"name":"a","type":"openai","baseUrl":"https://a","apiKey":"k","models":["m"]},
            {"name":"d","type":"openai","baseUrl":"https://d","apiKey":"k","default":true}
        ]));
        let picked = pick_channels(&cfg, &gw, "nope", None, None);
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].channel.name, "d");
    }

    #[test]
    fn rotation_advances_before_use() {
        let (gw, cfg) = cfg_with(json!([
            {"name":"a","type":"openai","baseUrl":"https://a","apiKey":"k","models":["m"]},
            {"name":"b","type":"openai","baseUrl":"https://b","apiKey":"k","models":["m"]}
        ]));
        let first = pick_channels(&cfg, &gw, "m", None, None)[0].channel.name.clone();
        let second = pick_channels(&cfg, &gw, "m", None, None)[0].channel.name.clone();
        assert_ne!(first, second, "round-robin must alternate");
    }

    #[test]
    fn locked_channel_is_excluded() {
        let (gw, cfg) = cfg_with(json!([
            {"name":"a","type":"openai","baseUrl":"https://a","apiKey":"k","models":["m"],"lockUntil":9999999999999i64},
            {"name":"b","type":"openai","baseUrl":"https://b","apiKey":"k","models":["m"]}
        ]));
        let picked = pick_channels(&cfg, &gw, "m", None, None);
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].channel.name, "b");
    }
}
