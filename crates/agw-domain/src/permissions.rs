//! 卡密权限：三张白名单 + 两个速率上限。
//!
//! 移植 `permissions.js`。语义上有两条必须原样保留：
//!
//! * **空白名单 = 不限制**。三张表（models / channels / branches）都是这样，
//!   所以"想限制到发卡实例"就必须显式写上那个实例名，空表反而全通；
//! * 通配符 `*` 匹配任意串，**大小写不敏感**；模式里其余字符一律按字面量处理
//!   （JS 那边是先把正则元字符转义再拼 `.*`，这里直接做逐段匹配，等价）。

use crate::model_ref::ModelEntry;

/// 卡密上挂的三张白名单。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct KeyLimits {
    pub models: Vec<String>,
    pub channels: Vec<String>,
    pub branches: Vec<String>,
}

/// 白名单清理：转成字符串、去首尾空白、丢掉空项。空项不能当模式用（`""` 只匹配空串）。
pub fn clean_list(items: &[String]) -> Vec<String> {
    items
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect()
}

/// `*` 通配、大小写不敏感的整串匹配。
///
/// 等价于 JS 的 `^escaped-with-.*$`，但没有正则引擎、也没有回溯。
pub fn wild_match(pattern: &str, value: &str) -> bool {
    let pat = pattern.to_lowercase();
    let val = value.to_lowercase();
    let parts: Vec<&str> = pat.split('*').collect();
    if parts.len() == 1 {
        return pat == val;
    }

    let head = parts[0];
    if !val.starts_with(head) {
        return false;
    }
    let mut pos = head.len();
    let last = parts.len() - 1;
    for (idx, part) in parts.iter().enumerate().skip(1) {
        if idx == last {
            if part.is_empty() {
                return true;
            }
            return val.len() >= pos + part.len() && val.ends_with(part);
        }
        if part.is_empty() {
            continue;
        }
        match val[pos..].find(part) {
            Some(off) => pos += off + part.len(),
            None => return false,
        }
    }
    true
}

/// 任一模式命中。空名字永远不命中 —— 免得一条空白名单把无名渠道放过去。
pub fn any_match(patterns: &[String], name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    patterns
        .iter()
        .any(|p| p == name || (p.contains('*') && wild_match(p, name)))
}

/// 空白名单 = 放行。
pub fn allows(patterns: &[String], name: &str) -> bool {
    let cleaned = clean_list(patterns);
    if cleaned.is_empty() {
        return true;
    }
    any_match(&cleaned, name)
}

pub fn allows_channel(limits: Option<&KeyLimits>, name: &str) -> bool {
    match limits {
        None => true,
        Some(l) => allows(&l.channels, name),
    }
}

pub fn allows_branch(limits: Option<&KeyLimits>, name: &str) -> bool {
    match limits {
        None => true,
        Some(l) => allows(&l.branches, name),
    }
}

/// 模型白名单同时接受**原名**和**复合引用**（`instance:channel:model`）。
pub fn allows_model(limits: Option<&KeyLimits>, names: &[&str]) -> bool {
    let Some(l) = limits else {
        return true;
    };
    let patterns = clean_list(&l.models);
    if patterns.is_empty() {
        return true;
    }
    names
        .iter()
        .any(|n| !n.is_empty() && any_match(&patterns, n))
}

/// 按渠道白名单裁剪渠道列表；没有卡密时原样返回。
pub fn filter_channels<'a, T, F>(
    limits: Option<&KeyLimits>,
    channels: &'a [T],
    name_of: F,
) -> Vec<&'a T>
where
    F: Fn(&T) -> &str,
{
    match limits {
        None => channels.iter().collect(),
        Some(_) => channels
            .iter()
            .filter(|c| allows_channel(limits, name_of(c)))
            .collect(),
    }
}

/// 便捷入口：一条模型条目在给定卡密下是否可见（原名或复合名任一命中即可）。
pub fn entry_visible(limits: Option<&KeyLimits>, entry: &ModelEntry) -> bool {
    allows_model(limits, &[entry.id.as_str(), entry.plain.as_str()])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn wildcard_matches_whole_string_only() {
        assert!(wild_match("gpt-*", "gpt-4o"));
        assert!(!wild_match("gpt-*", "my-gpt-4o"));
        assert!(wild_match("*-preview", "o1-preview"));
        assert!(wild_match("*", "anything"));
        assert!(wild_match("*", ""));
        assert!(wild_match("a*b*c", "axxbyyc"));
        assert!(!wild_match("a*b*c", "axxbyy"));
        assert!(wild_match("exact", "exact"));
        assert!(!wild_match("exact", "exactly"));
    }

    #[test]
    fn wildcard_is_case_insensitive() {
        assert!(wild_match("GPT-*", "gpt-4o"));
        assert!(wild_match("gpt-4o", "GPT-4O"));
    }

    #[test]
    fn wildcard_treats_other_characters_literally() {
        // 这些在正则里是元字符；转义后必须按字面量比较
        assert!(wild_match("a.b(c)", "a.b(c)"));
        assert!(!wild_match("a.b(c)", "axb(c)"));
        assert!(wild_match("m+", "m+"));
        assert!(!wild_match("m+", "mm"));
    }

    #[test]
    fn any_match_rejects_empty_name() {
        assert!(!any_match(&s(&["*"]), ""));
        assert!(any_match(&s(&["*"]), "x"));
    }

    #[test]
    fn empty_whitelist_allows_everything() {
        assert!(allows(&[], "anything"));
        assert!(allows(&s(&["  ", ""]), "anything"));
        assert!(!allows(&s(&["only"]), "other"));
    }

    #[test]
    fn channel_and_branch_whitelists_respect_absence_of_key() {
        let limits = KeyLimits {
            channels: s(&["DeepSeek-*"]),
            branches: s(&["Main"]),
            ..Default::default()
        };
        assert!(allows_channel(None, "whatever"));
        assert!(allows_channel(Some(&limits), "DeepSeek-Official"));
        assert!(!allows_channel(Some(&limits), "SenseNova"));
        assert!(allows_branch(Some(&limits), "Main"));
        assert!(!allows_branch(Some(&limits), "Alt"));
    }

    #[test]
    fn model_whitelist_accepts_plain_and_composite() {
        let limits = KeyLimits {
            models: s(&["deepseek-*", "Main:Alt:m2"]),
            ..Default::default()
        };
        assert!(allows_model(Some(&limits), &["deepseek-v4-pro"]));
        assert!(allows_model(Some(&limits), &["Main:Alt:m2"]));
        assert!(!allows_model(Some(&limits), &["gpt-4o"]));
        assert!(allows_model(None, &["anything"]));
        assert!(allows_model(Some(&KeyLimits::default()), &["anything"]));
    }

    #[test]
    fn filter_channels_keeps_order_and_drops_non_matching() {
        struct Ch {
            name: String,
        }
        let chans: Vec<Ch> = ["a", "b", "c"]
            .iter()
            .map(|n| Ch {
                name: n.to_string(),
            })
            .collect();
        let limits = KeyLimits {
            channels: s(&["a", "c"]),
            ..Default::default()
        };
        let kept = filter_channels(Some(&limits), &chans, |c| c.name.as_str());
        let names: Vec<&str> = kept.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["a", "c"]);
        assert_eq!(filter_channels(None, &chans, |c| c.name.as_str()).len(), 3);
    }

    #[test]
    fn entry_visibility_follows_both_names() {
        let entry = ModelEntry {
            id: "Main:A:dup".to_string(),
            plain: "dup".to_string(),
            instance: "Main".to_string(),
            channel: "A".to_string(),
            model: "dup".to_string(),
            composite: true,
        };
        let by_plain = KeyLimits {
            models: s(&["dup"]),
            ..Default::default()
        };
        let by_id = KeyLimits {
            models: s(&["Main:A:*"]),
            ..Default::default()
        };
        assert!(entry_visible(Some(&by_plain), &entry));
        assert!(entry_visible(Some(&by_id), &entry));
        assert!(!entry_visible(
            Some(&KeyLimits {
                models: s(&["other"]),
                ..Default::default()
            }),
            &entry
        ));
    }
}
