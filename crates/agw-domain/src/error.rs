//! 领域层错误。
//!
//! 约定：领域错误不带状态码、不带响应体。状态码是 `agw-gateway` 的事，
//! 这样同一套校验逻辑既能被管理 API 复用，也能被 CLI 复用。

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DomainError {
    /// 引用拼接时任一必要片段为空。
    EmptyReference,
    /// 引用无法解析成 `instance:channel:model`。
    InvalidReference(String),
    /// 白名单条目无法当作通配模式使用。
    InvalidPattern(String),
}

impl fmt::Display for DomainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyReference => f.write_str("model reference segment is empty"),
            Self::InvalidReference(s) => write!(f, "invalid model reference: {s}"),
            Self::InvalidPattern(s) => write!(f, "invalid whitelist pattern: {s}"),
        }
    }
}

impl std::error::Error for DomainError {}
