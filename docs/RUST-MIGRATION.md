# Rust 重构：契约基线与迁移设计

状态：阶段 0 进行中。本文件是**契约**，不是愿望清单。凡是写进「必须逐位一致」的条目，
Rust 实现与 `*.js` 行为对不上就算 bug，不按「新实现更合理」处理。

## 1. 迁移原则

1. **先契约，后代码。** 行为契约写进本文件并配上测试，才允许动实现。
2. **JS 是基线，不是参照物。** 迁移期 Node 版本保持可运行，作为差分测试的对照组和回滚路径。
3. **一次只换一条链路。** 转发链路 → 管理 API → 面板/插件/运维，前一段稳定前不开始下一段。
4. **不夹带"顺手改进"。** 已知缺陷按第 3 节单独裁定，改与不改都要留痕，不在移植途中悄悄变形。
5. **数据兼容优先于代码漂亮。** 配置、密钥、会话、用量文件的旧格式必须能直接读。

## 2. 已裁定的安全策略

这三条决定了实现形态，先定下来，避免迁移过程中反复摇摆。

### 2.1 TLS 必须 fail-closed

* TLS 已启用而证书不可用（缺失 / 损坏 / 不可读 / 私钥不匹配）→ **启动失败**，不降级成明文。
* 多实例主监听器与兼容端口分别覆盖上述四种证书异常。
* 目标实例的 TLS 策略在**最终选定实例之后**再校验一次：`instance:channel:model`
  的跨实例切换发生在常规前缀检查之后，只查一次等于没查。
* 不允许出现"配置里写了 TLS、实际在跑明文"的状态；日志警告不算交代。

### 2.2 扩展端点默认拒绝不可计量请求

* `/v1/*` 里未走协议转换、由 `passthrough.js` 接手的路径，必须显式定义计量策略。
* 无法可靠识别模型（如 multipart 无 JSON `model` 字段）或无法估算 token 的请求：**默认拒绝**。
* 放行只能由管理员逐项显式开启（独立配额或明确豁免），不能靠"没认出来所以不算数"。
* 拒绝时的响应形态（状态码、错误体）在实现前先定，并写进差分测试。

### 2.3 管理员卡密仅限管理用途

* `role === "admin"` 的卡密不参与普通 API 鉴权；用它调 `/v1/*` 应被拒绝。
* 同步修改：运行时校验、面板文案、`docs/PLUGIN-PROTOCOL.md`、`test/key_roles_test.js`
  （该测试目前断言管理员卡密可以聊天，与本条冲突，需一并改）。
* 在四处一致之前，任何一方都不能被当成既定契约。

## 3. 其余已知缺口（迁移中处理，不在第一批）

| # | 缺口 | 处理阶段 | 备注 |
|---|---|---|---|
| 4 | `https://` 代理被规范成明文 HTTP 代理 | 阶段 2 | 要么实现带证书校验的 TLS 代理，要么直接拒绝该配置 |
| 5 | 代理 Agent 缓存键不含认证信息 | 阶段 2 | 缓存身份纳入凭据指纹，补双凭据隔离测试 |
| 6 | 用量文件以完整卡密为键、权限/原子性不足 | 阶段 4 | 不可逆哈希 + 目录权限 + 原子替换 + 旧文件迁移 |
| 8 | 公告列表卡片 `innerHTML` 未转义 | 阶段 4 | 面板侧修复，Rust 网关不涉及 |
| 9 | 插件在网关进程内执行，manifest 不是沙箱 | 阶段 5 | 先决定保留/隔离/暂缓，再谈移植 |
| 10 | 管理登录接受 URL 凭据（`key`/`totp`/`adminKey2`） | 阶段 4 | 迁到请求头/请求体，加来源级限速 |
| 11 | 插件下载跟随重定向、允许 HTTP、解压无上限 | 阶段 5 | 限 HTTPS、限重定向、限解压后大小、拒绝危险 tar 项 |

## 4. 模块划分

Cargo workspace，按职责切，不把网关、转换、管理 API 塞进一个二进制大模块。

| crate | 职责 | 依赖 | 状态 |
|---|---|---|---|
| `agw-domain` | 模型引用、卡密权限、领域错误；无 IO、无 serde | 无 | 已落地 |
| `agw-sse` | SSE 增量解析与单行上限 | 无 | 已落地 |
| `agw-config` | 配置模型、严格校验、默认值、旧格式迁移、加密格式兼容 | `agw-domain` | 未开始 |
| `agw-proto` | OpenAI / Claude / Gemini / Responses 的正反转换与 usage 归一 | `agw-domain` | 未开始 |
| `agw-upstream` | 代理（HTTP/SOCKS）、超时、重试、熔断、渠道选择 | `agw-config` | 未开始 |
| `agw-auth` | 卡密角色、白名单、RPM/TPM 预留与结算 | `agw-domain` | 未开始 |
| `agw-store` | 会话、用量、统计、请求记录的持久化与权限 | `agw-domain` | 未开始 |
| `agw-gateway` | HTTP 入口、路由装配、生命周期、优雅关闭 | 以上全部 | 未开始 |

**零依赖策略**：`agw-domain` 与 `agw-sse` 只依赖 `std`。迁移期任何一次 `cargo test`
都不该因为网络或版本漂移失败；要引第三方库（serde、hyper、tokio 等）由对应 crate 单独决定，
并在 `Cargo.toml` 里钉死版本。

## 5. 必须逐位一致的行为

### 5.1 模型引用（`modelref.js` → `agw-domain::model_ref`）

* `tokenize`：空白折叠为 `-`；模型名永不替换。
* `parse_ref`：只按**前两个**冒号切分，其余整段算模型名；任一段为空 → 不是引用。
* `channel_match`：精确 → 大小写不敏感 → 空格/下划线/连字符视为等同；只在精确失败时降级。
* `build_refs`：仅同名冲突的模型升级为 `instance:channel:model`；原名继续可用。
* token 冲突（同层两个名字折叠成同一 token）时，**退回原拼写**，宁可留空格也不让两个渠道撞成一个 id。

### 5.2 卡密权限（`permissions.js` → `agw-domain::permissions`）

* **空白名单 = 不限制**（三张表都是）。想限制到发卡实例，必须显式写实例名。
* `*` 通配、大小写不敏感、其余字符按字面量处理（不是正则）。
* 模型白名单同时匹配**原名**与**复合名**。
* 空名字永不命中 —— 免得一条空白名单把无名渠道放过去。

### 5.3 SSE（`sse.js` → `agw-sse`）

* 接受 LF / CRLF / 裸 CR；CRLF 可跨 chunk 拆分。
* EOF 时 flush 最后一行与最后一个事件；不要求结尾空行。
* 首 chunk 的 BOM 去掉。
* 保留原始字段行（`raw`），注释行不进 `raw`。
* `data:` 后**只**去掉一个空格。
* 单行 8 MiB 上限；超限残片连同该物理行剩余部分一起丢弃，
  且"整行到达但超限"与"跨 chunk 长到超限"结果必须一致。

## 6. 测试与验收

* 单元测试与 JS 测试**同名同断言**（`sse_line_cap_test.js` → `runaway_line_is_capped_and_dropped` 等）。
* 阶段 6 才做跨实现差分：同一组输入分别跑 Node 与 Rust，比对响应体与流事件序列。
* 本机没有 Rust 工具链（`rustc` / `cargo` 均不存在），编译与测试全部在 GitHub Actions 里跑。
  推送到 `rust/core` 即触发 `.github/workflows/rust.yml`：
  `cargo check --all-targets` → `cargo test` → `cargo clippy -D warnings`。
  **本地没有编译器，所以"CI 绿"是唯一的可用性证据**；本地跑不了就说跑不了，不许口头声称通过。
* 格式化同样在 CI 里做：CI 先跑 `cargo fmt`，若产生改动就把 `crates/` 作为 `formatted-src`
  产物上传并让 `Format gate` 失败；取回覆盖后再推：
  `gh run download <run-id> -n formatted-src -D /tmp/fmt && cp -r /tmp/fmt/. crates/`
* 当前状态（2026-12-11）：38 个单测全绿，clippy 零告警，`cargo fmt --check` 通过。

## 7. 第一批交付物

* `Cargo.toml`（workspace，`unsafe_code = forbid`，clippy `all = deny`）
* `.github/workflows/rust.yml`：check / test / clippy / fmt 四道闸
* `crates/agw-domain`：`model_ref`、`permissions`、`error`，含 22 个测试
* `crates/agw-sse`：`SseParser` + 增量 UTF-8 解码，含 16 个测试
* 本文件

CI 抓到的两个问题已修：`channel_match("", "")` 在 JS 里是 `true`（精确相等先命中），
测试断言写反了；`retry` 分支的内层 `if` 触发 `clippy::collapsible_match`。

未做：任何网络、配置读取、加密、持久化代码。阶段 1 从 `agw-config` 开始，
先立 AES-GCM 测试向量，再谈兼容。
