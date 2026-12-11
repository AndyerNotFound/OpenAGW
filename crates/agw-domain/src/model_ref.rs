//! `instance:channel:model` 模型引用。
//!
//! 逐位移植 `modelref.js`。对外可观察的行为必须保持不变：
//!
//! 1. [`tokenize`] 把空白折叠成 `-`（实例名、渠道名进 URL / 命令行时最容易被吞掉的就是空格）；
//! 2. [`parse_ref`] 只按**前两个**冒号切分，剩下的整段都算模型名
//!    —— 模型名里自带 `:` 也安全，Gemini 的 `/v1beta/models/<ref>:generateContent` 也照样能切；
//! 3. [`build_refs`] 只给**同名冲突**的模型升级成复合 id，其余保持原名
//!    —— 老客户端和已发的卡密白名单不受影响；
//! 4. 复合 id 的实例段/渠道段如果和同层另一个名字撞 token，就退回原拼写，
//!    宁可留一个空格，也不让两个不同渠道映射成同一个 id。

use std::collections::{HashMap, HashSet};

/// 引用分隔符。RFC 3986 允许 `:` 出现在 path segment 里，所以放 URL 里不会坏。
pub const SEP: char = ':';

/// 实例名 / 渠道名的公开 token：空白一律换成 `-`。
///
/// 模型名**永不**替换 —— 它要原样送去上游。
pub fn tokenize(name: &str) -> String {
    name.split_whitespace().collect::<Vec<_>>().join("-")
}

/// 拼一个公开引用；任一必要片段为空则返回空串（调用方把空串读作"没有引用"）。
pub fn make_ref(instance: &str, channel: &str, model: &str) -> String {
    let i = tokenize(instance);
    let c = tokenize(channel);
    if i.is_empty() || c.is_empty() || model.is_empty() {
        return String::new();
    }
    let sep = SEP;
    format!("{i}{sep}{c}{sep}{model}")
}

/// 拼一个原始引用：保留原空白，只给内部排查和日志用。
pub fn make_ref_raw(instance: &str, channel: &str, model: &str) -> String {
    if instance.is_empty() || channel.is_empty() || model.is_empty() {
        return String::new();
    }
    let sep = SEP;
    format!("{instance}{sep}{channel}{sep}{model}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelRef {
    pub instance: String,
    pub channel: String,
    pub model: String,
}

/// 切分引用。`None` 表示"不是合法的三段式引用"，调用方按普通模型名处理。
pub fn parse_ref(s: &str) -> Option<ModelRef> {
    let i = s.find(SEP)?;
    if i == 0 {
        return None;
    }
    let rest = &s[i + SEP.len_utf8()..];
    let j = rest.find(SEP)?;
    if j == 0 {
        return None;
    }
    let model = &rest[j + SEP.len_utf8()..];
    if model.is_empty() {
        return None;
    }
    Some(ModelRef {
        instance: s[..i].to_string(),
        channel: rest[..j].to_string(),
        model: model.to_string(),
    })
}

/// 宽松的实例名/渠道名比较：精确 → 大小写不敏感 → 空格/下划线/连字符视为等同。
///
/// 只在精确匹配失败时才降级，免得名字里本来就带连字符的正常渠道被误判。
pub fn channel_match(want: &str, actual: &str) -> bool {
    if want == actual {
        return true;
    }
    if want.to_lowercase() == actual.to_lowercase() {
        return true;
    }
    let norm = |x: &str| -> String {
        x.to_lowercase()
            .chars()
            .filter(|c| !c.is_whitespace() && !matches!(c, '_' | '-'))
            .collect()
    };
    let a = norm(want);
    !a.is_empty() && a == norm(actual)
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChannelView {
    pub name: String,
    pub models: Vec<String>,
    /// `modelMap` 的键参与 id 生成，值留给路由层；保持插入顺序以便输出稳定。
    pub model_map: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct InstanceView {
    pub name: String,
    pub channels: Vec<ChannelView>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelEntry {
    /// 对外暴露的 id：冲突时是复合引用，否则就是模型原名。
    pub id: String,
    pub plain: String,
    pub instance: String,
    pub channel: String,
    pub model: String,
    pub composite: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ModelCatalog {
    pub entries: Vec<ModelEntry>,
    /// 发生同名冲突的**原始模型名**，供日志/调试用。
    pub conflicts: Vec<String>,
}

/// 由实例列表算出 `/v1/models` 的 id 列表。
///
/// 传入的实例应当已经按卡密实例白名单裁剪过，并已由调用方排序。
pub fn build_refs(instances: &[InstanceView]) -> ModelCatalog {
    // 1) token 冲突检测（实例层 + 实例内的渠道层）
    let mut inst_tok: HashMap<String, Option<String>> = HashMap::new();
    for inst in instances {
        if inst.name.is_empty() {
            continue;
        }
        let t = tokenize(&inst.name);
        match inst_tok.get(&t).cloned() {
            Some(Some(orig)) if orig != inst.name => {
                inst_tok.insert(t, None);
            }
            Some(_) => {}
            None => {
                inst_tok.insert(t, Some(inst.name.clone()));
            }
        }
    }

    let mut ch_tok: HashMap<String, Option<String>> = HashMap::new();
    for inst in instances {
        if inst.name.is_empty() {
            continue;
        }
        for ch in &inst.channels {
            if ch.name.is_empty() {
                continue;
            }
            let k = format!("{}\u{0}{}", tokenize(&inst.name), tokenize(&ch.name));
            match ch_tok.get(&k).cloned() {
                Some(Some(orig)) if orig != ch.name => {
                    ch_tok.insert(k, None);
                }
                Some(_) => {}
                None => {
                    ch_tok.insert(k, Some(ch.name.clone()));
                }
            }
        }
    }

    let inst_label = |name: &str| -> String {
        let t = tokenize(name);
        match inst_tok.get(&t) {
            Some(Some(orig)) if orig.as_str() == name => t,
            _ => name.to_string(),
        }
    };
    let ch_label = |inst: &str, ch: &str| -> String {
        let k = format!("{}\u{0}{}", tokenize(inst), tokenize(ch));
        match ch_tok.get(&k) {
            Some(Some(orig)) if orig.as_str() == ch => tokenize(ch),
            _ => ch.to_string(),
        }
    };

    // 2) 按遍历顺序收集 (instance, channel, model) 三元组
    let mut occ: Vec<(String, String, String)> = Vec::new();
    let mut seen: HashSet<(String, String, String)> = HashSet::new();
    for inst in instances {
        if inst.name.is_empty() {
            continue;
        }
        for ch in &inst.channels {
            if ch.name.is_empty() {
                continue;
            }
            let mut names: Vec<String> = Vec::new();
            for m in &ch.models {
                if !m.is_empty() {
                    names.push(m.clone());
                }
            }
            for (k, _) in &ch.model_map {
                if !k.is_empty() && !names.iter().any(|n| n == k) {
                    names.push(k.clone());
                }
            }
            for m in names {
                let key = (inst.name.clone(), ch.name.clone(), m);
                if !seen.insert(key.clone()) {
                    continue;
                }
                occ.push(key);
            }
        }
    }

    let mut count: HashMap<String, usize> = HashMap::new();
    for (_, _, model) in &occ {
        *count.entry(model.clone()).or_insert(0) += 1;
    }
    let mut conflicts: Vec<String> = count
        .iter()
        .filter(|(_, n)| **n > 1)
        .map(|(m, _)| m.to_string())
        .collect();
    conflicts.sort();
    let conflict_set: HashSet<String> = conflicts.iter().cloned().collect();

    let entries = occ
        .into_iter()
        .map(|(instance, channel, model)| {
            let composite = conflict_set.contains(&model);
            let sep = SEP;
            let id = if composite {
                format!(
                    "{}{}{}{}{model}",
                    inst_label(&instance),
                    sep,
                    ch_label(&instance, &channel),
                    sep
                )
            } else {
                model.clone()
            };
            ModelEntry {
                id,
                plain: model.clone(),
                instance,
                channel,
                model,
                composite,
            }
        })
        .collect();

    ModelCatalog { entries, conflicts }
}

/// 卡密在 `/v1/models` 上的可见性：白名单匹配**原名**或**复合名**（向后兼容）。
///
/// `groups_match` 是分组索引的判定回调，由调用方注入 —— 领域层不认识分组存储。
pub fn filter_entries<F>(
    entries: &[ModelEntry],
    key: Option<&KeyFilter>,
    groups_match: F,
) -> Vec<ModelEntry>
where
    F: Fn(&str, &[String]) -> bool,
{
    let Some(key) = key else {
        return entries.to_vec();
    };
    if key.models.is_empty() && key.groups.is_empty() {
        return entries.to_vec();
    }
    entries
        .iter()
        .filter(|e| {
            if !key.models.is_empty()
                && !key.models.contains(&e.id)
                && !key.models.contains(&e.plain)
            {
                return false;
            }
            if !key.groups.is_empty() && !groups_match(&e.plain, &key.groups) {
                return false;
            }
            true
        })
        .cloned()
        .collect()
}

/// [`filter_entries`] 需要的卡密字段。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct KeyFilter {
    pub models: Vec<String>,
    pub groups: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inst(name: &str, channels: Vec<ChannelView>) -> InstanceView {
        InstanceView {
            name: name.to_string(),
            channels,
        }
    }

    fn chan(name: &str, models: &[&str]) -> ChannelView {
        ChannelView {
            name: name.to_string(),
            models: models.iter().map(|m| m.to_string()).collect(),
            model_map: Vec::new(),
        }
    }

    #[test]
    fn tokenize_folds_whitespace_to_hyphens() {
        assert_eq!(tokenize("  DeepSeek   Official "), "DeepSeek-Official");
        assert_eq!(tokenize("MotoMoto\t2"), "MotoMoto-2");
        assert_eq!(tokenize("plain"), "plain");
        assert_eq!(tokenize("   "), "");
    }

    #[test]
    fn make_ref_needs_all_three_segments() {
        assert_eq!(
            make_ref("Main", "DeepSeek Official", "m1"),
            "Main:DeepSeek-Official:m1"
        );
        assert_eq!(make_ref("", "c", "m"), "");
        assert_eq!(make_ref("i", "  ", "m"), "");
        assert_eq!(make_ref("i", "c", ""), "");
    }

    #[test]
    fn parse_ref_splits_on_first_two_colons_only() {
        let r = parse_ref("Main:DeepSeek-Official:deepseek-v4:pro").expect("three segments");
        assert_eq!(r.instance, "Main");
        assert_eq!(r.channel, "DeepSeek-Official");
        assert_eq!(r.model, "deepseek-v4:pro");
    }

    #[test]
    fn parse_ref_rejects_non_references() {
        assert_eq!(parse_ref("gpt-4o"), None);
        assert_eq!(parse_ref(":c:m"), None);
        assert_eq!(parse_ref("i::m"), None);
        assert_eq!(parse_ref("i:c:"), None);
        assert_eq!(parse_ref(""), None);
    }

    #[test]
    fn channel_match_tolerates_separator_spelling() {
        assert!(channel_match("DeepSeek Official", "DeepSeek Official"));
        assert!(channel_match("deepseek official", "DeepSeek Official"));
        assert!(channel_match("DeepSeek-Official", "DeepSeek Official"));
        assert!(channel_match("DeepSeek_Official", "DeepSeek Official"));
        assert!(channel_match("deepseekofficial", "DeepSeek Official"));
        assert!(!channel_match("DeepSeek", "DeepSeek Official"));
        // JS 里 "" === "" 先命中精确分支，所以两个空名字算匹配
        assert!(channel_match("", ""));
    }

    #[test]
    fn unique_models_keep_plain_names() {
        let cat = build_refs(&[
            inst("Main", vec![chan("A", &["m1", "m2"])]),
            inst("Alt", vec![chan("B", &["m3"])]),
        ]);
        let ids: Vec<&str> = cat.entries.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["m1", "m2", "m3"]);
        assert!(cat.conflicts.is_empty());
        assert!(cat.entries.iter().all(|e| !e.composite));
    }

    #[test]
    fn colliding_models_become_composite_ids() {
        let cat = build_refs(&[
            inst(
                "Main",
                vec![chan("DeepSeek Official", &["deepseek-v4-pro"])],
            ),
            inst("Fake", vec![chan("SenseNova Router", &["deepseek-v4-pro"])]),
        ]);
        assert_eq!(cat.conflicts, ["deepseek-v4-pro"]);
        let ids: Vec<&str> = cat.entries.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "Main:DeepSeek-Official:deepseek-v4-pro",
                "Fake:SenseNova-Router:deepseek-v4-pro"
            ]
        );
        assert!(cat.entries.iter().all(|e| e.composite));
    }

    #[test]
    fn model_map_keys_participate_in_id_generation() {
        let mut ch = chan("A", &["m1"]);
        ch.model_map.push(("alias".to_string(), "m1".to_string()));
        let cat = build_refs(&[inst("Main", vec![ch])]);
        let ids: Vec<&str> = cat.entries.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["m1", "alias"]);
    }

    #[test]
    fn token_collision_falls_back_to_original_spelling() {
        // 同一个实例里 "A B" 和 "A-B" 折叠成同一个 token，两个都得退回原拼写
        let cat = build_refs(&[inst(
            "Main",
            vec![chan("A B", &["dup"]), chan("A-B", &["dup"])],
        )]);
        let ids: Vec<&str> = cat.entries.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["Main:A B:dup", "Main:A-B:dup"]);
    }

    #[test]
    fn duplicate_entries_are_collapsed() {
        let mut ch = chan("A", &["m1", "m1"]);
        ch.model_map.push(("m1".to_string(), "m1".to_string()));
        let cat = build_refs(&[inst("Main", vec![ch])]);
        assert_eq!(cat.entries.len(), 1);
    }

    #[test]
    fn filter_entries_matches_plain_and_composite_names() {
        let cat = build_refs(&[
            inst("Main", vec![chan("A", &["dup", "solo"])]),
            inst("Alt", vec![chan("B", &["dup"])]),
        ]);
        let by_plain = filter_entries(
            &cat.entries,
            Some(&KeyFilter {
                models: vec!["solo".to_string()],
                groups: Vec::new(),
            }),
            |_, _| true,
        );
        assert_eq!(by_plain.len(), 1);
        assert_eq!(by_plain[0].id, "solo");

        let by_composite = filter_entries(
            &cat.entries,
            Some(&KeyFilter {
                models: vec!["Alt:B:dup".to_string()],
                groups: Vec::new(),
            }),
            |_, _| true,
        );
        assert_eq!(by_composite.len(), 1);
        assert_eq!(by_composite[0].instance, "Alt");

        // 白名单里的原名匹配所有同名复合条目（向后兼容）
        let by_conflict_name = filter_entries(
            &cat.entries,
            Some(&KeyFilter {
                models: vec!["dup".to_string()],
                groups: Vec::new(),
            }),
            |_, _| true,
        );
        assert_eq!(by_conflict_name.len(), 2);
    }

    #[test]
    fn filter_entries_empty_whitelist_allows_everything() {
        let cat = build_refs(&[inst("Main", vec![chan("A", &["m1"])])]);
        let all = filter_entries(&cat.entries, Some(&KeyFilter::default()), |_, _| false);
        assert_eq!(all.len(), 1);
    }

    #[test]
    fn filter_entries_applies_group_index() {
        let cat = build_refs(&[inst("Main", vec![chan("A", &["m1", "m2"])])]);
        let out = filter_entries(
            &cat.entries,
            Some(&KeyFilter {
                models: Vec::new(),
                groups: vec!["cheap".to_string()],
            }),
            |plain, groups| groups.iter().any(|g| g == plain),
        );
        assert!(out.is_empty(), "no model belongs to the 'cheap' group");
    }
}
