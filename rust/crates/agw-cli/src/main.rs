//! `agw` — the Rust build's command line.
//!
//! Deliberately small in this round: `run`, `gen-config`, `version`. The Node `agw.js` carries a
//! full interactive editor (`inst`, `chan`, `router`, `card`, …); those subcommands belong to a
//! later round and are listed as remaining work rather than faked here.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use agw_config::Config;
use agw_gateway::state::Gateway;
use serde_json::json;

const DEFAULT_CONFIG: &str = "data/config.json";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None | Some("run") => run(&args[1..]),
        Some("gen-config") => gen_config(&args[1..]),
        Some("version") | Some("--version") | Some("-v") => {
            println!("agw (rust) {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some("help") | Some("--help") | Some("-h") => {
            usage();
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("unknown command: {other}");
            usage();
            ExitCode::FAILURE
        }
    }
}

fn usage() {
    println!(
        "agw (rust) {}\n\n\
         USAGE:\n  agw run [--config <path>]\n  agw gen-config [<path>]\n  agw version\n\n\
         ENV:\n  AGW_CONFIG   config path used by `run` when --config is absent",
        env!("CARGO_PKG_VERSION")
    );
}

fn config_path(args: &[String]) -> PathBuf {
    let mut i = 0;
    while i < args.len() {
        if (args[i] == "--config" || args[i] == "-c") && i + 1 < args.len() {
            return PathBuf::from(&args[i + 1]);
        }
        i += 1;
    }
    if let Ok(p) = std::env::var("AGW_CONFIG") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    PathBuf::from(DEFAULT_CONFIG)
}

fn run(args: &[String]) -> ExitCode {
    let path = config_path(args);
    let cfg = match Config::load(&path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("cannot load {}: {e}", path.display());
            eprintln!("hint: `agw gen-config {}` writes a starter file", path.display());
            return ExitCode::FAILURE;
        }
    };
    for w in &cfg.warnings {
        eprintln!("{w}");
    }

    let tls = cfg.tls();
    if cfg.get("redact").and_then(|r| r.get("enable")).and_then(serde_json::Value::as_bool).unwrap_or(true) {
        eprintln!("⚠ 隐私过滤（redact）在 Rust 版本中尚未实现：请求与响应都不会被过滤。");
    }
    if tls.enable {
        // Safety over convenience: serving plaintext while the config says TLS is a silent
        // downgrade. The Node build falls back to HTTP on a certificate error (server.js:534);
        // this build refuses until the TLS listener is ported.
        eprintln!(
            "TLS 已在配置中开启，但 Rust 版本尚未实现 TLS 监听。拒绝以明文启动（避免静默降级）。\n\
             请在配置里关闭 tls.enable，或使用 Node 版本。"
        );
        return ExitCode::FAILURE;
    }

    let (host, port) = cfg.listen();
    let cfg = Arc::new(cfg);
    let gw = Arc::new(Gateway::new(cfg));

    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("cannot start runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    runtime.block_on(async move {
        agw_gateway::log::info(&format!("agw (rust) {} starting", env!("CARGO_PKG_VERSION")));
        if let Err(e) = agw_gateway::server::serve(gw, &host, port).await {
            eprintln!("server stopped: {e}");
        }
    });
    ExitCode::SUCCESS
}

fn gen_config(args: &[String]) -> ExitCode {
    let path = args.first().map(PathBuf::from).unwrap_or_else(|| PathBuf::from(DEFAULT_CONFIG));
    if path.exists() {
        eprintln!("{} already exists, refusing to overwrite", path.display());
        return ExitCode::FAILURE;
    }
    let example = json!({
        "listen": { "host": "0.0.0.0", "port": 16384 },
        "maxBodyBytes": 67108864,
        "connectTimeout": 15000,
        "responseTimeout": 180000,
        "proxies": {},
        "redact": { "enable": true, "response": false, "extra": [] },
        "channels": [
            {
                "name": "my-provider",
                "type": "openai",
                "baseUrl": "https://api.deepseek.com",
                "apiKey": "sk-REPLACE-ME",
                "models": ["deepseek-chat", "deepseek-reasoner"],
                "default": true
            }
        ]
    });
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    match std::fs::write(&path, format!("{}\n", serde_json::to_string_pretty(&example).unwrap())) {
        Ok(()) => {
            println!("wrote {}", path.display());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("cannot write {}: {e}", path.display());
            ExitCode::FAILURE
        }
    }
}
