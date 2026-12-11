//! TLS 启动策略：证书不可用就是**启动失败**，绝不降级成明文。
//!
//! 现状（`server.js` / `pool.js`）是证书读失败后照旧 `createServer()`，
//! 外部只看到一行警告日志，配置里写着 TLS 的部署实际在跑明文 —— 这是 P0 第一条。
//!
//! 这里把判定收成一个函数，让"读证书"和"决定要不要起服务"之间没有缝：
//! 要么拿到可用的 [`TlsMaterial`]，要么拿到一个必须让进程退出的 [`TlsError`]。
//!
//! ## 为什么 key/cert 是否配对要由调用方传进来
//!
//! 真正权威的配对检查在 TLS 库那边：rustls 的 `with_single_cert()` 会返回
//! `Error::InconsistentKeys`。自己手写一遍 RSA/EC 公钥推导既容易写错，
//! 又会和运行时用的库给出两套结论。
//!
//! 所以 [`resolve_tls`] 要求调用方必须提供一个 `verify` 闭包 —— 它是**必填参数**，
//! 不是可选项。谁想把这条检查跳过去，就得显式写一个永远返回 `Ok(())` 的闭包，
//! 那种事在 review 里藏不住。

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;

/// TLS 配置。字段名与 `config.json` 里的 `tls` 段对应。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TlsSettings {
    pub enable: bool,
    pub cert_file: PathBuf,
    pub key_file: PathBuf,
}

impl TlsSettings {
    pub fn disabled() -> Self {
        Self::default()
    }

    pub fn enabled(cert_file: impl Into<PathBuf>, key_file: impl Into<PathBuf>) -> Self {
        Self {
            enable: true,
            cert_file: cert_file.into(),
            key_file: key_file.into(),
        }
    }
}

/// 已经验证过结构的证书材料。拿到它才允许开 TLS 监听。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsMaterial {
    /// 原样的 PEM 字节，交给 TLS 库自己解析。
    pub cert_pem: Vec<u8>,
    pub key_pem: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TlsStartup {
    /// 配置里没开 TLS，走明文（这是明确的配置选择，不是降级）。
    Disabled,
    Enabled(TlsMaterial),
}

#[derive(Debug)]
pub enum TlsError {
    /// `enable: true` 但证书/私钥路径是空的。
    NotConfigured,
    /// 路径存在性检查失败（文件不存在）。
    Missing { path: PathBuf },
    /// 存在但读不出来（权限、是目录、I/O 错误）。
    Unreadable { path: PathBuf, source: io::Error },
    /// 读到了，但不是可用的 PEM/DER。
    Corrupt { path: PathBuf, reason: String },
    /// 证书与私钥不配对（由调用方注入的 verify 判定）。
    KeyMismatch(String),
}

impl fmt::Display for TlsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotConfigured => f.write_str("TLS is enabled but cert/key paths are empty"),
            Self::Missing { path } => write!(f, "TLS file not found: {}", path.display()),
            Self::Unreadable { path, source } => {
                write!(f, "TLS file unreadable: {} ({source})", path.display())
            }
            Self::Corrupt { path, reason } => {
                write!(f, "TLS file is not usable: {} ({reason})", path.display())
            }
            Self::KeyMismatch(m) => write!(f, "certificate and private key do not match: {m}"),
        }
    }
}

impl std::error::Error for TlsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Unreadable { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// 决定这次启动要不要开 TLS，以及拿什么材料开。
///
/// 返回 `Err` 时调用方**必须**让进程退出，不允许退回明文监听。
pub fn resolve_tls<F>(settings: &TlsSettings, verify: F) -> Result<TlsStartup, TlsError>
where
    F: Fn(&[u8], &[u8]) -> Result<(), String>,
{
    if !settings.enable {
        return Ok(TlsStartup::Disabled);
    }
    if settings.cert_file.as_os_str().is_empty() || settings.key_file.as_os_str().is_empty() {
        return Err(TlsError::NotConfigured);
    }

    let cert_pem = read_file(&settings.cert_file)?;
    let key_pem = read_file(&settings.key_file)?;

    let cert_blocks = parse_pem(&cert_pem).map_err(|reason| TlsError::Corrupt {
        path: settings.cert_file.clone(),
        reason,
    })?;
    if cert_blocks.is_empty() {
        return Err(TlsError::Corrupt {
            path: settings.cert_file.clone(),
            reason: "no PEM block found".to_string(),
        });
    }
    if !cert_blocks
        .iter()
        .any(|(label, _)| label.eq_ignore_ascii_case("CERTIFICATE"))
    {
        return Err(TlsError::Corrupt {
            path: settings.cert_file.clone(),
            reason: "no CERTIFICATE block found".to_string(),
        });
    }

    let key_blocks = parse_pem(&key_pem).map_err(|reason| TlsError::Corrupt {
        path: settings.key_file.clone(),
        reason,
    })?;
    if key_blocks
        .iter()
        .any(|(label, _)| label.eq_ignore_ascii_case("ENCRYPTED PRIVATE KEY"))
    {
        return Err(TlsError::Corrupt {
            path: settings.key_file.clone(),
            reason: "encrypted private key is not supported".to_string(),
        });
    }
    let has_key = key_blocks.iter().any(|(label, _)| {
        label.eq_ignore_ascii_case("PRIVATE KEY")
            || label.eq_ignore_ascii_case("RSA PRIVATE KEY")
            || label.eq_ignore_ascii_case("EC PRIVATE KEY")
    });
    if !has_key {
        return Err(TlsError::Corrupt {
            path: settings.key_file.clone(),
            reason: "no private key block found".to_string(),
        });
    }

    verify(&cert_pem, &key_pem).map_err(TlsError::KeyMismatch)?;

    Ok(TlsStartup::Enabled(TlsMaterial { cert_pem, key_pem }))
}

fn read_file(path: &Path) -> Result<Vec<u8>, TlsError> {
    match fs::metadata(path) {
        Ok(m) if !m.is_file() => {
            return Err(TlsError::Unreadable {
                path: path.to_path_buf(),
                source: io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"),
            });
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(TlsError::Missing {
                path: path.to_path_buf(),
            });
        }
        Err(source) => {
            return Err(TlsError::Unreadable {
                path: path.to_path_buf(),
                source,
            });
        }
    }
    fs::read(path).map_err(|source| TlsError::Unreadable {
        path: path.to_path_buf(),
        source,
    })
}

/// 极简 PEM 解析：只认 `-----BEGIN X-----` / `-----END X-----` 之间的 base64，
/// 并做一次 DER 序列头检查。目的是把"明显不是证书的东西"挡在启动之前，
/// 不是替代 TLS 库的完整解析。
fn parse_pem(pem: &[u8]) -> Result<Vec<(String, Vec<u8>)>, String> {
    let text = std::str::from_utf8(pem).map_err(|_| "PEM is not valid UTF-8".to_string())?;
    let mut blocks: Vec<(String, Vec<u8>)> = Vec::new();
    let mut current: Option<(String, String)> = None;

    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("-----BEGIN ") {
            if current.is_some() {
                return Err("nested PEM block".to_string());
            }
            let label = rest.trim_end_matches('-').trim().to_string();
            if label.is_empty() {
                return Err("empty PEM label".to_string());
            }
            current = Some((label, String::new()));
        } else if let Some(rest) = line.strip_prefix("-----END ") {
            let label = rest.trim_end_matches('-').trim();
            let (begin_label, body) = current
                .take()
                .ok_or_else(|| "END without BEGIN".to_string())?;
            if !begin_label.eq_ignore_ascii_case(label) {
                return Err("BEGIN/END label mismatch".to_string());
            }
            let der = B64
                .decode(body.as_bytes())
                .map_err(|_| format!("invalid base64 in {begin_label} block"))?;
            if der.len() < 2 || der[0] != 0x30 {
                return Err(format!("{begin_label} is not a DER SEQUENCE"));
            }
            blocks.push((begin_label, der));
        } else if let Some((_, body)) = current.as_mut() {
            body.push_str(line);
        }
    }

    if current.is_some() {
        return Err("unterminated PEM block".to_string());
    }
    Ok(blocks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    /// 结构合法的 DER SEQUENCE（不是真证书，只用来过结构检查）
    const FAKE_CERT_DER: [u8; 5] = [0x30, 0x03, 0x02, 0x01, 0x00];
    const FAKE_KEY_DER: [u8; 5] = [0x30, 0x03, 0x02, 0x01, 0x01];

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let p =
                std::env::temp_dir().join(format!("agw-tls-{tag}-{}-{nanos}", std::process::id()));
            fs::create_dir_all(&p).expect("mkdir");
            Self(p)
        }

        fn write(&self, name: &str, body: &[u8]) -> PathBuf {
            let p = self.0.join(name);
            fs::write(&p, body).expect("write");
            p
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn pem(label: &str, der: &[u8]) -> Vec<u8> {
        format!(
            "-----BEGIN {label}-----\n{}\n-----END {label}-----\n",
            B64.encode(der)
        )
        .into_bytes()
    }

    fn ok_verify(_cert: &[u8], _key: &[u8]) -> Result<(), String> {
        Ok(())
    }

    #[test]
    fn disabled_returns_disabled_without_touching_disk() {
        let s = TlsSettings {
            enable: false,
            cert_file: PathBuf::from("/nonexistent/cert.pem"),
            key_file: PathBuf::from("/nonexistent/key.pem"),
        };
        assert_eq!(resolve_tls(&s, ok_verify).unwrap(), TlsStartup::Disabled);
    }

    #[test]
    fn enabled_with_empty_paths_fails_closed() {
        let s = TlsSettings {
            enable: true,
            cert_file: PathBuf::new(),
            key_file: PathBuf::new(),
        };
        assert!(matches!(
            resolve_tls(&s, ok_verify),
            Err(TlsError::NotConfigured)
        ));
    }

    #[test]
    fn missing_files_fail_closed() {
        let dir = TempDir::new("missing");
        let s = TlsSettings::enabled(dir.path("cert.pem"), dir.path("key.pem"));
        match resolve_tls(&s, ok_verify) {
            Err(TlsError::Missing { path }) => assert!(path.ends_with("cert.pem")),
            other => panic!("expected Missing, got {other:?}"),
        }
    }

    #[test]
    fn directory_instead_of_file_fails_closed() {
        let dir = TempDir::new("isdir");
        let cert = dir.path("cert.pem");
        fs::create_dir(&cert).expect("mkdir");
        let key = dir.write("key.pem", &pem("PRIVATE KEY", &FAKE_KEY_DER));
        let s = TlsSettings::enabled(cert, key);
        assert!(matches!(
            resolve_tls(&s, ok_verify),
            Err(TlsError::Unreadable { .. })
        ));
    }

    #[test]
    fn garbage_certificate_fails_closed() {
        let dir = TempDir::new("garbage");
        let cert = dir.write("cert.pem", b"this is not a certificate\n");
        let key = dir.write("key.pem", &pem("PRIVATE KEY", &FAKE_KEY_DER));
        let s = TlsSettings::enabled(cert, key);
        assert!(matches!(
            resolve_tls(&s, ok_verify),
            Err(TlsError::Corrupt { .. })
        ));
    }

    #[test]
    fn unterminated_pem_fails_closed() {
        let dir = TempDir::new("unterminated");
        let cert = dir.write("cert.pem", b"-----BEGIN CERTIFICATE-----\nMAMCAQA=\n");
        let key = dir.write("key.pem", &pem("PRIVATE KEY", &FAKE_KEY_DER));
        let s = TlsSettings::enabled(cert, key);
        assert!(matches!(
            resolve_tls(&s, ok_verify),
            Err(TlsError::Corrupt { .. })
        ));
    }

    #[test]
    fn key_file_without_key_block_fails_closed() {
        let dir = TempDir::new("nokey");
        let cert = dir.write("cert.pem", &pem("CERTIFICATE", &FAKE_CERT_DER));
        let key = dir.write("key.pem", &pem("CERTIFICATE", &FAKE_CERT_DER));
        let s = TlsSettings::enabled(cert, key);
        assert!(matches!(
            resolve_tls(&s, ok_verify),
            Err(TlsError::Corrupt { .. })
        ));
    }

    #[test]
    fn encrypted_private_key_is_rejected_explicitly() {
        let dir = TempDir::new("enckey");
        let cert = dir.write("cert.pem", &pem("CERTIFICATE", &FAKE_CERT_DER));
        let key = dir.write("key.pem", &pem("ENCRYPTED PRIVATE KEY", &FAKE_KEY_DER));
        let s = TlsSettings::enabled(cert, key);
        match resolve_tls(&s, ok_verify) {
            Err(TlsError::Corrupt { reason, .. }) => {
                assert!(reason.contains("encrypted"), "got: {reason}")
            }
            other => panic!("expected Corrupt, got {other:?}"),
        }
    }

    #[test]
    fn valid_pair_is_accepted_and_pem_is_preserved() {
        let dir = TempDir::new("ok");
        let cert_bytes = pem("CERTIFICATE", &FAKE_CERT_DER);
        let key_bytes = pem("PRIVATE KEY", &FAKE_KEY_DER);
        let cert = dir.write("cert.pem", &cert_bytes);
        let key = dir.write("key.pem", &key_bytes);
        let s = TlsSettings::enabled(cert, key);

        match resolve_tls(&s, ok_verify).expect("should be enabled") {
            TlsStartup::Enabled(m) => {
                assert_eq!(m.cert_pem, cert_bytes);
                assert_eq!(m.key_pem, key_bytes);
            }
            other => panic!("expected Enabled, got {other:?}"),
        }
    }

    #[test]
    fn key_mismatch_fails_closed() {
        let dir = TempDir::new("mismatch");
        let cert = dir.write("cert.pem", &pem("CERTIFICATE", &FAKE_CERT_DER));
        let key = dir.write("key.pem", &pem("PRIVATE KEY", &FAKE_KEY_DER));
        let s = TlsSettings::enabled(cert, key);
        let err = resolve_tls(&s, |_c, _k| Err("InconsistentKeys".to_string())).unwrap_err();
        assert!(matches!(err, TlsError::KeyMismatch(_)));
        assert!(err.to_string().contains("InconsistentKeys"));
    }

    #[test]
    fn verify_receives_the_raw_files() {
        let dir = TempDir::new("verify");
        let cert_bytes = pem("CERTIFICATE", &FAKE_CERT_DER);
        let key_bytes = pem("PRIVATE KEY", &FAKE_KEY_DER);
        let cert = dir.write("cert.pem", &cert_bytes);
        let key = dir.write("key.pem", &key_bytes);
        let s = TlsSettings::enabled(cert, key);

        let calls = AtomicUsize::new(0);
        let out = resolve_tls(&s, |c, k| {
            calls.fetch_add(1, Ordering::SeqCst);
            assert_eq!(c, cert_bytes.as_slice());
            assert_eq!(k, key_bytes.as_slice());
            Ok(())
        })
        .expect("enabled");
        assert!(matches!(out, TlsStartup::Enabled(_)));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "verify must run exactly once"
        );
    }

    #[test]
    fn cert_chain_with_several_blocks_is_accepted() {
        let dir = TempDir::new("chain");
        let mut cert_bytes = pem("CERTIFICATE", &FAKE_CERT_DER);
        cert_bytes.extend_from_slice(&pem("CERTIFICATE", &FAKE_CERT_DER));
        let cert = dir.write("cert.pem", &cert_bytes);
        let key = dir.write("key.pem", &pem("RSA PRIVATE KEY", &FAKE_KEY_DER));
        let s = TlsSettings::enabled(cert, key);
        assert!(matches!(
            resolve_tls(&s, ok_verify),
            Ok(TlsStartup::Enabled(_))
        ));
    }

    #[test]
    fn non_der_base64_is_rejected() {
        let dir = TempDir::new("nonder");
        // 合法 base64，但不是 DER SEQUENCE（首字节不是 0x30）
        let cert = dir.write(
            "cert.pem",
            b"-----BEGIN CERTIFICATE-----\nAQIDBAU=\n-----END CERTIFICATE-----\n",
        );
        let key = dir.write("key.pem", &pem("PRIVATE KEY", &FAKE_KEY_DER));
        let s = TlsSettings::enabled(cert, key);
        assert!(matches!(
            resolve_tls(&s, ok_verify),
            Err(TlsError::Corrupt { .. })
        ));
    }
}
