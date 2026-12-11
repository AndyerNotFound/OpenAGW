//! `agw-domain` — 与传输无关的领域模型。
//!
//! 这一层只回答"这个东西是什么"，不碰 socket、不碰文件、不碰 serde。
//! 第一批搬过来的是三样在 JS 里散落各处、却必须逐位兼容的东西：
//!
//! * [`model_ref`] —— `instance:channel:model` 引用、token 冲突降级、`/v1/models` 的 id 生成；
//! * [`permissions`] —— 卡密白名单的通配符语义（`*`，大小写不敏感，空表 = 不限制）；
//! * [`error`] —— 领域层错误，不携带任何 HTTP 概念。
//!
//! 这里刻意零依赖：迁移期任何一次 `cargo test` 都不该因为网络或版本漂移而失败。

pub mod error;
pub mod model_ref;
pub mod permissions;

pub use error::DomainError;
pub use model_ref::{
    ChannelView, InstanceView, ModelCatalog, ModelEntry, ModelRef, SEP, build_refs, channel_match,
    make_ref, make_ref_raw, parse_ref, tokenize,
};
pub use permissions::{
    KeyLimits, allows, allows_branch, allows_channel, allows_model, any_match, clean_list,
    wild_match,
};
