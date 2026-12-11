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
| `agw-config` | 配置文档规范化、加密（`AGWENC1`）、TLS 启动策略；`paramOverride` 归一化待补 | `aes-gcm`/`scrypt`/`base64`/`serde`/`serde_json` | 已落地 |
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

### 5.4 配置加密（`crypt.js` → `agw-config::crypto`）

* 格式：`"AGWENC1:" + base64(salt[16] | iv[12] | authTag[16] | ciphertext)`。
  tag **在前**，不是 GCM 原生的 `ct||tag`。
* KDF：`scrypt(pass, salt, 32, N=16384, r=8, p=1)`，即 log2N = **14**。参数写死在常量里，
  不开放给调用方 —— 允许传参早晚有人传 15，旧密文当场变乱码。
* 明文 UTF-8；载荷短于 45 字节一律拒。
* 已知答案向量由仓库里的 `crypt.js` 用固定 salt/iv 生成，**加密方向也要求逐字节一致**。
  只测"自己加密自己解密"证明不了兼容，那种测试在参数漂移时照样是绿的。
* 与 JS 的唯一有意偏离：**空明文直接拒绝**。`crypt.js` 会把空串加密成 44 字节，
  然后被自己的 `<45` 规则拒掉 —— 写出去的文件谁也读不回来。配置文件不会是空的，
  所以这条不破坏任何真实数据。

### 5.5 TLS 启动（`server.js` / `pool.js` → `agw-config::tls`）

* `enable: true` 时，证书缺失 / 不可读 / 不是 PEM / 没有 CERTIFICATE 块 /
  私钥块缺失 / 私钥被口令加密 / 证书与私钥不配对 —— 全部返回 `Err`，**调用方必须退出**。
* 证书与私钥是否配对，由调用方注入的 `verify` 闭包判定，且是**必填参数**：
  阶段 2 接到 rustls 的 `with_single_cert()`（不匹配返回 `Error::InconsistentKeys`）。
  自己手写 RSA/EC 公钥推导既容易错，又会和运行时库给出两套结论。
* `enable: false` 返回 `Disabled`，不碰磁盘 —— 那是明确的配置选择，不是降级。

### 5.6 配置规范化（`config.js` → `agw-config::model`）

* **保留整棵 JSON**，只改认识的键。面板会把配置读出来改几个字段再写回，
  强类型 + `deny_unknown_fields` 会在升级时静默删掉用户配置里本版本还没实现的字段。
* 数值一律走 JS 的 `Number(x) || def` 语义：`0` / `""` / `null` / 非数字都回落默认值。
  注意缺省值要**先于**钳制算出来（`keyLength` 就栽在这：先钳到 8 再判零，缺省值永远是 8）。
* 渠道只认 `openai` / `gemini` / `claude`；缺 `baseUrl` 整条跳过并记账。
  `baseUrl` 去掉尾部斜杠，`path` 必须是站内路径（完整 URL 一律拒绝）。
* `adminKey` 并入 `webToken` 后删除 —— 唯一一处"迁移即丢字段"，但两份凭据并存更危险。
* `https://` 代理**保留 `tls` 标志**，不再被悄悄规范成明文 HTTP；是否可用由 `agw-upstream` 决定。
* 已下线的键（`users` / `registration` / `webTokenPrev` / `openaiExtras` / `tls.port`）直接删除，
  免得它们被写回磁盘继续误导人。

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
* 当前状态（2026-12-11）：86 个单测全绿，clippy 零告警，`cargo fmt --check` 通过，`Cargo.lock` 已入库。

## 7. 已交付

**第一批**

* `Cargo.toml`（workspace，`unsafe_code = forbid`，clippy `all = deny`）+ 入库的 `Cargo.lock`
* `.github/workflows/rust.yml`：check / test / clippy / fmt 四道闸
* `crates/agw-domain`：`model_ref`、`permissions`、`error`，22 个测试
* `crates/agw-sse`：`SseParser` + 增量 UTF-8 解码，16 个测试
* 本文件

**第二批**

* `crates/agw-config::crypto`：`AGWENC1` 读写，13 个测试，含 4 个来自 `crypt.js` 的已知答案
* `crates/agw-config::tls`：`resolve_tls` fail-closed 判定，13 个测试

**第三批**

* `crates/agw-config::model`：配置文档规范化（`applyDefaults` + `loadConfig` 移植），23 个测试
* CI：锁文件过期也拦；格式化判定只看 `crates/`（`cargo generate-lockfile` 的 churn 曾让它每次都误报）

CI 抓到的五个问题：`channel_match("", "")` 在 JS 里是 `true`（精确相等先命中），测试断言写反；
`retry` 分支触发 `clippy::collapsible_match`；`VEC2_IV` 未使用；`truthy` 签名与 `Option::map` 不匹配；
`keyLength` 缺省值被下界 8 顶掉。另外两处 `!(x > 0.0)` 触发 `neg_cmp_op_on_partial_ord`。

未做：`agw-proto`、`agw-upstream`、`agw-auth`、`agw-store`、`agw-gateway`，
以及配置里的 `paramOverride` 归一化（`override.js` 单独移植）。
下一批做 `agw-auth` 的卡密角色 —— 管理员卡密那条裁定要在鉴权落地时就钉死。
