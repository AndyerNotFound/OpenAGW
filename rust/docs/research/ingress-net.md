# 入站路径匹配 + 出站拨号/代理语义（Rust 重写规范基线）

来源：/workspace/OpenAGW 只读调研。行号对应调研时 HEAD 版本。行为结论以代码原文为准，推断处标 `[推断]`，未核实处标「不确定」。

## 0. 覆盖范围

| 主题 | 权威文件 | 覆盖 |
|---|---|---|
| 入站入口顺序 / 公开白名单 | server.js:40-101 | 完整 |
| 多实例前缀剥离 / 停用 / tlsBlocked | pool.js:327-374 | 完整 ※ |
| secret panel `/<sid>/admin/...` | surface.js:14-38；paths.js:8-21 | 完整 |
| 端点补全 completePath | endpoints.js:21-88 | 完整 |
| path lock / 方言端点 / joinUrl | passthrough.js:82；sync.js:116-182；upstream.js:16-24 | 完整 ※ |
| SOCKS5 / CONNECT 握手 / 代理串 | proxy.js:16-116；config.js:21-42 | 完整 |
| 超时 / TLS 入站 / 出站 insecure | config.js:100-111；server.js:527-596；pool.js:97-143 | 完整 ※ |
| 错误分类 / 重试环 / body 已发出 | proxy.js:183-186；record.js:648-800 | 重试环 ※ |
| 面板鉴权内部（sid 生成、cookie） | panel-auth.js | **漏** |

※ = 清单外文件（pool.js / upstream.js / sync.js / record.js），只读了上表点名的函数，未通读；引用均带精确行号，可单独复核。

## 1. 入站路径匹配

**1.1 入口顺序（顺序即语义，不能重排）** — server.js:40-101 `handleHttp`：

1. `const u = new URL(req.url,'http://localhost'); let p = u.pathname;`（:43-44）。**只有 pathname，不含 query**；query 留在 `u.search` 供后段单独取。
2. 面板匹配 `surfaceMatch`（:52-66）——**在实例路由之前**，所以面板路径不需要 `/<inst>/` 前缀。
3. 实例路由 `poolRoute`（:67-72）——剥离前缀、选定 cfg。
4. 端点补全 `completePath`（:82-90）——**在剥离之后**，补的是剥完的 `/chat/completions`。
5. 公开白名单（:95-101）——**在补全之后**，所以补全不可能重开被关闭的路径。

**1.2 多实例前缀剥离** — pool.js:334-374 `poolRoute`，按序命中：

1. **端口优先**：`req.socket.localPort` 既非 mainPort 也非 mainTlsPort（:335-346）→ 查 `pool.portOwner`，命中则 `{cfg, path: p, via:'port'}`，**不剥前缀**；端口无归属 → 404。
2. **主端口按首段**：`/^\/([A-Za-z0-9_-]{1,32})(?=\/|$)/` 且 `!RESERVED_PATHS.has(m[1])`（:347）。`RESERVED_PATHS`（paths.js:10-18）= `v1 v1beta v1alpha admin api auth profile plugins dashboard health status credits user favicon.ico robots.txt`。命中保留字 → 视为无前缀，走分支 5。
3. **端点首段豁免**：`isEndpointHead(m[1]) && completePath(p) !== p` → 归 default，路径不剥（:356-362）。
4. 首段不是实例且不可补全 → 404 `未知实例: <name>`（:363）——拼错的实例名必须报错，不能静默落 default。
5. **剥离**：`const rest = p.slice(name.length + 1) || '/'`（:367）。`|| '/'` 是必需的：`/inst` → `/`，不是空串。
6. 停用实例 `cfg._disabled && !isPanelPath(p)` → 503（:341, :366）。面板豁免理由见 paths.js:17-18：停实例不能把开实例的面板一起关掉。
7. `tlsBlocked` 拦截（:368，见 §4.2）；最后兜底 default（:371-374），default 停用同样 503。

> 单实例模式：server.js:485-487 显式 `state.CUR_POOL = null` → **完全不做前缀剥离**，`/foo/v1/...` 只会因白名单 404。

**1.3 secret panel 路径** — surface.js：

- `ADMIN_RE = /^\/([A-Za-z0-9_-]{16,128})\/admin(?=\/|$)/`（:14）。sid **16-128** 字符，实例名 **1-32**（paths.js:8）——两种形态靠长度区间区分，不是靠前缀。
- 逐实例比对 `panelAuth.readCached(c, name)` 的 sid，`panelAuth.safeEqual` 常量时间比较（:31）；命中返回 `path: p.slice(sid.length+1) || '/'`（:33）= 剥掉 sid 只剩 `/admin/...`。
- 形态对但无主 → `{unknown:true}`（:35）→ server.js:64-65 直接 404。原文：`the panel cannot be found by probing /admin or /auth`（surface.js:8-10）。
- 白名单只在 `req._panelSid` 存在时放行 `/admin`（server.js:100）→ **裸 `/admin` 永远 404**。
- 面板仍受实例权限约束：server.js:61-64 复用同一个 `tlsBlocked`。

**1.4 completePath 白名单规则** — endpoints.js `completePath` :62-77：

- 只有两张表：`EXACT`（:21-30）、`PREFIXES`（:31-41）。`isKnownEndpoint`（:46-53）= 剥掉 `/v1|/v1beta|/v1alpha` 后命中 EXACT 或以某 PREFIX 开头。
- 候选生成：① 折叠重复斜杠（:64）；② 去尾斜杠并 `|| '/'` 兜底（:65）；③ 版本号重复折叠 `DUP_VERSION = /^\/(v1beta|v1alpha|v1)(?:\/\1)+(?=\/|$)/`（:43）；④ 裸路径补 `/v1`。
- **唯一的安全阀是采纳规则**：`for (const q of out) if (isKnownEndpoint(q)) return q;`（:75），都不命中 `return p`（:76）。即"只在落到真实端点时才改写"，不是"给所有路径加前缀"。
- 由此天然满足三条不变量（endpoint_completion_test.js:105-124 逐条断言）：改写必为已知端点、必须幂等、必须落在 `/v1*` 之下。

**1.5 公开路径白名单** — server.js:95-101：

```text
/v1 | /v1/*   /v1beta | /v1beta/*   /user | /user/*   /plugins | /plugins/*
/api/app | /api/app/*   (req._panelSid && (/admin | /admin/*))
```

其余一律 404 `not found: <METHOD> <p>`（:101）。注意 `/v1alpha` **不在**白名单，但补全表认它（endpoints.js:47）→ 补成 `/v1alpha/...` 后仍被打回 404。`[推断]` 刻意只把 alpha 当补全输入形态，不当可服务前缀。

**1.6 为什么 /health /status 必须 404** — 三处独立关闭，缺一不可：

1. 不在 EXACT/PREFIXES → 补全补不出来（endpoints.js:21-24 原文：`the closed prefixes ... are absent, so completion can never re-open a route the whitelist closed`）；版本折叠也只对已知端点生效，`/v1/v1/health` 原样透传（endpoint_completion_test.js:55）。
2. 在 RESERVED_PATHS → 不会被当成实例名（pool.js:347），否则一个叫 `health` 的实例就能把 `/health` 变成可达路径。
3. 不在白名单 → 404（server.js:95-101）。

理由：一个端口同时承载"实例前缀 + 面板 + 卡片 API"，任何"网关自身"路径都会变成指纹；`/health` `/status` 是标准探活点，回 200 等于确认这里跑着 OpenAGW。`[推断]` 这是设计意图（代码只写 `keep 404ing`，server.js:91-93），三条关闭路径本身是硬事实。

## 2. 渠道 baseUrl + path 拼接

**2.1 三种情况互斥，path lock > 方言默认 > 客户端透传**：

1. **path lock**：`ch.path` 非空时**所有**入站端点都打同一路径。`const targetPath = ch.path || pathname;   // channel path lock: exact override, client path/query ignored`（passthrough.js:82）；`const lockedPath = ch.path || null`（sync.js:135），其后**六处**分支一律 `joinUrl(ch.baseUrl, lockedPath || <方言路径>)`（sync.js:138, 151, 158-159, 166, 172, 178-181）。
2. **方言默认端点**：openai → `/v1/chat/completions` 或 `/v1/responses`（`upApi==='responses'` 由 `chUsesResponses` 决定：`ch.useResponses` 显式值优先，否则 `clientApi==='responses'`，sync.js:109-113）；claude → `/v1/messages`；gemini → `/v1beta/models/{encodeURIComponent(model)}:generateContent|streamGenerateContent`，流式且 `alt=sse` 时补 `?alt=sse`（sync.js:159, 181）。
3. **客户端路径透传**：仅 `/v1/*` 且非转换端点（server.js:331 `isPassthru = p.startsWith('/v1/') && !isConvEndpoint(p)`）。server.js:382 把 **`p + (u.search || '')`** 整串交给 `handleExtraEndpoint`，再当 passthrough.js:82 的 `pathname`。

**2.2 query string**：

- 转换端点（chat/messages/responses/gemini）：**客户端 query 完全丢弃**，`built.url` 里没有 `u.search`（sync.js:138-181）。唯一保留的是 Gemini `alt=sse`，且是**语义化重建**（`u.searchParams.get('alt')==='sse'` → server.js:329），不是透传。
- 透传端点：path+query 原样（path_lock_test.js:97 断言 `/plain/v1/foo/bar?z=1`）。
- path lock：只有 `ch.path` 自带的 query 存活（测试用 `custom/chat?fixed=1`，path_lock_test.js:78-83）；`normalizeChannelPath` **不禁止** query（config.js:44-50）。

**2.3 尾斜杠规则（三道）**：

- 加载期 `baseUrl: String(ch.baseUrl).replace(/\/+$/, '')`（config.js:184）。
- 拼接期 `const b = String(base||'').replace(/\/+$/,'')`（upstream.js:17）——防运行期改过 baseUrl。
- 防重复版本号（upstream.js:18-21）：`suffix==='/v1' && /\/v1$/.test(b)` 直接返回 b（/v1beta 同理）；`/v1beta/xxx` → `b+suffix.slice(7)`；`/v1/xxx` → `b+suffix.slice(3)`。
- `ch.path` 必须以 `/` 开头否则补；完整 URL 被拒并 logErr（config.js:48-50）。

## 3. 出站拨号

**3.1 直连**：共享 agent `{keepAlive:true, keepAliveMsecs:15000, maxSockets:16}`（proxy.js:123-128）；`insecure` 时 https 侧换 `rejectUnauthorized:false`（:173）。**没有 connect 超时**（§3.6）。

**3.2 SOCKS5 握手字节** — proxy.js:63-92 `socks5Connect`：

1. 问候 `[0x05, n, ...methods]`：有凭据 `n=2,[0x00,0x02]`，无凭据 `[0x00]`（:65-66）——**同时提供 no-auth 与 user/pass**。
2. 读 `[ver, method]`：ver 必为 5；`method===2` → `[0x01,ulen,user...,pwlen,pass...]`（:68-74），回 `[_,status]`，`status!==0` → `socks5: auth failed (status N)`（:76-77）；`method===0` → 直接继续（:78）；其它 → `no acceptable auth method`。
3. CONNECT `[0x05,0x01,0x00,0x03,len,domain...,port_hi,port_lo]`（:83-85）——**ATYP 恒为 3（域名）**，目标是 IP 也一样。
4. 回 `[ver,rep,rsv,atyp]`：`rep!==0` 按 REPS 表报错（1 general failure / 2 not allowed by ruleset / 3 network unreachable / 4 host unreachable / 5 connection refused / 6 TTL expired / 7 command not supported / 8 address type not supported，:87-90）。
5. 按 atyp 吞掉 BND.ADDR+BND.PORT（1→6，3→`1+n+2`，4→18，:92-97），吞完才算握手结束；TCP 到达 ≠ 隧道可用。

**3.3 HTTP CONNECT** — proxy.js:94-102：

`CONNECT <host>:<port> HTTP/1.1\r\nHost: <host>:<port>\r\n[Proxy-Authorization: Basic base64(user:pass)\r\n]\r\n`（末行必须再跟一个空行）。读到 `\r\n\r\n` 为止，取首行第二个字段 `parseInt`，**必须 2xx**，否则 `http proxy: CONNECT rejected: <首行>`。不看响应体、不处理 407 挑战。

**3.4 失败语义** — proxy.js:104-116 `dialViaProxy`：任何异常 → `sock.destroy()`，message 改写为 `[proxy <type>://<host>:<port>] <原消息>`（:112），再抛。握手成功后 `r.detach()`（:113）移走全部 reader 监听，socket 原样交给 Agent——**隧道建立后网关不再解析隧道内任何字节**。

**3.5 代理串解析** — config.js:21-42 `normalizeProxy`：

- 对象形式：`type` 缺省 `socks5`；`socks`/`socks5h` 归一为 `socks5`（:25）；`username`/`password` 空串视为未设置（:26-27）；缺 host 或 port → `null`（:29）。
- 字符串形式（:32）：`^(socks5h?|socks|http|https)://(?:([^:@/]+)(?::([^@/]*))?@)?([^:/@]+):(\d+)/?$`。凭据 `decodeURIComponent`（:38-39）；**scheme `https` 也映射成 `type:'http'`**（:36）。
- 无效串 → `null`，loadConfig 跳过并 logErr（config.js:133-137）；渠道引用不存在的代理名 → logErr + **回落直连**（proxy.js:164）。

**3.6 两个超时分别管哪一段**：

| 参数 | 默认 | 生效位置 | 覆盖范围 |
|---|---|---|---|
| `connectTimeout` | 15000（config.js:100） | `proxy._timeout`（proxy.js:165, 193）→ `dialTcp(proxy.host, proxy.port, t)`（:136, :147, :196-197） | **只覆盖"到代理"那一跳 TCP**。`connect` 回调里 `sock.setTimeout(0)` 清掉（proxy.js:21）。直连完全不用。 |
| `responseTimeout` | 180000（config.js:101） | `req.setTimeout(..., () => req.destroy(new Error('upstream idle timeout (Ns)')))`（upstream.js:52） | socket 空闲计时：等响应头、**响应体中途的停顿**都算；SSE 两个 chunk 间隔超时同样被杀。 |
结论：**没有覆盖"直连上游的 TCP 连接"和"SOCKS5/CONNECT 握手阶段"的超时**。

**3.7 DNS 解析在哪一端** — 三种出站都不在本地解析，**全部由对端解析**：

- 直连：系统解析器（`net.connect`/Agent）。SOCKS5：ATYP=3 发主机名字符串（proxy.js:83-85）。CONNECT：发 `<hostname>:<port>` 文本（:96）。
- 因此 **`socks5` 与 `socks5h` 在本实现里毫无区别**：两者在 config.js:25/:36 都归一成 `'socks5'`，而 `'socks5'` 路径本身就恒为远端解析。想"本地解析后发 IP"需 ATYP=1，代码里没有这条分支。
- 副作用：`ENOTFOUND`/`EAI_AGAIN` 只可能出现在直连路径。

## 4. TLS

**4.1 上游 insecure**：

- 直连：`ch.insecure` → `new https.Agent({...o, rejectUnauthorized:false})`（proxy.js:173；makeFreshAgents 同，:196）。
- 走代理：`HttpsTunnelAgent` 手工建 TLS —— `tls.connect({socket: raw, servername: options.servername || host, rejectUnauthorized: !this.insecure, ALPNProtocols:['http/1.1']})`（proxy.js:148-156）。
- 重写注意：隧道模式下 Agent 自身的 TLS 选项全部失效，实际只有 `insecure` 一位 + `servername` 回落 host 生效，ALPN 被钉成 `http/1.1`。

**4.2 服务端 TLS 失败关闭——两条路径行为相反**：

- **多实例 pool（真 fail-closed）**：`readTlsCfg` 读证书失败返回 `null`（pool.js:99-110）。`poolDesiredPorts` 里 default 失败 → 退回明文主端口并 logErr `退回明文; 开启 TLS 的实例将无法访问`（:129-131）；**非 default 的 TLS 实例失败 → 不进 desired 表 → 不监听自身端口**（:139-143），只在主端口留一个永远进不去的 `/<name>/`。
- **单实例（fail-open）**：证书读失败只 logErr 三行提示，然后 `if (!tlsCfg)` 走**纯 HTTP 启动**（server.js:534-550）。`[推断]` 历史分叉，与 pool 策略相反。
- **明文入口拒绝 TLS 实例**：`tlsBlocked`（pool.js:327-331）——`pool.tlsOnly.has(name) && !req.socket.encrypted` → `{status:400, error:'实例 X 已开启 TLS: 只能通过主端口 HTTPS 的 /X/ 访问…'}`。两个调用点：pool.js:368、server.js:61-64。
- 测试：tls_fail_closed_test.js:49（坏证书实例端口未监听，不回退明文）、:52-53（经明文主端口访问被拒且 body 含 `TLS`）。

**4.3 单实例单入口（不能明文+密文双开）**：

- server.js:553-554：`// TLS serves pure HTTPS on listen.port (tls.port is ignored: one entry per instance)` + `const httpsPort = port;`——TLS 时只在 listen.port 开 HTTPS。
- config.js:110-111：`cfg.tls.port = null; // legacy field, ignored` 后 `delete`——旧字段在规范化阶段抹掉，防热重载复活。
- pool 侧：TLS 实例永不分配自身端口（pool.js:139-143）；主端口用 **default 实例**的 tls 决定 https/明文（:126-133）。
- 测试：tls_single_entry_test.js:63-68（TLS 实例端口未监听 / 明文实例端口仍在 / 主端口不再接受明文）。

## 5. 连接错误分类

**5.1 判据是 message 文本，不是错误码**（proxy.js:183-186 `isConnErr`）：

`/socket hang up|ECONNRESET|EPIPE|ECONNREFUSED|EAI_AGAIN|ENETUNREACH|EHOSTUNREACH|ENOTFOUND/i.test(String(e.message))`

**5.2 重试预算**：

- 连接级：`cfg.connRetry` 默认 2（config.js:103）。`retrySameOrNext`（record.js:658-671）：先**同渠道重试**（`setTimeout(() => doSend(true), 400 * connRetries)`，用 `makeFreshAgents` 开新连接，proxy.js:190-198），预算用完才换渠道。passthrough.js:80-94 同规则但没有状态码退避层。
- 状态码级：`SAME_RETRYABLE = {408,429,500,502,503,504,529}`（sync.js:103）→ 先同渠道退避（`Retry-After` 优先，否则 `400*2^n`，上限 15s，record.js:720-731），用完换渠道；`RETRYABLE = {401,403,408,409,425,429,500,502,503,504,529}`（sync.js:101）→ passthrough **直接换渠道**（passthrough.js:96-110）。
- 伪成功：`statusCode < 400 && /text\/html/i.test(content-type)` 当上游故障，走同一重试链（record.js:688-702）。

**5.3 原样返回客户端的**：

- 非重试 4xx（如 400）或候选耗尽 → **透传上游 status + content-type + body**，附加 `X-AI-Gateway-Channel`（record.js:787-793；passthrough.js:110-121）。耗尽时返回的是**最后一个上游的真实状态码**，不是 502。
- 未拿到响应就失败 → 网关自造 `502 'upstream request failed: …'`（record.js:683-684；passthrough.js:94）。

**5.4 body 已经写出去之后出错**：

- 响应头写失败：`headersSent` 为真 → `res.destroy()` 硬断；未发出 → 502 JSON（record.js:163-165, 272-274）。
- 流中途上游断/超时：状态码与头已在线上，**无法再改**。处理方式是"体面收尾"——`upRes.on('error')`/`on('close')` 里只 `res.end()`（record.js:204, 226, 329, 393）；裸直通另用 `upRes.on('close', …res.end())` 兜底（:252）。客户端看到**截断的响应体**（SSE 少结尾 `[DONE]`）。
- 改写管道额外补 `[DONE]` 并由 `finishPipe` 冲尾行，避免 write-after-end 丢字节（record.js:201-204 注释、248-250）。
- `res.on('error', () => {})`（record.js:152）必须吞掉——注释原文：write-after-end 曾以 uncaughtException 打死整个进程。
- 客户端主动断开：`res.on('close')` + `req.on('aborted')` → `killUp()` 销毁 upReq/upRes 并 settle 499（record.js:144-151）。
- 上游发完不关连接：2.5s 后强制 `res.end()`（record.js:127-138）。

## 6. 重写时不能照抄的坑

1. **`connectTimeout` 名不副实**：直连没有 connect 超时；经代理时只覆盖到代理那一跳 TCP，握手段被 `setTimeout(0)` 清掉（proxy.js:21）。Rust 必须拆 connect / handshake / response 三档。
2. **`isConnErr` 文本匹配 → 代理路径全漏**：SOCKS5 的 `connection refused`、`host unreachable`（proxy.js:88-90 的 REPS 文案）和 `connect timeout (h:p)`（:16-23）都不含大写错误码，正则匹配不上 → **代理侧失败一次都不会同渠道重试**，直接换渠道。（用同一正则实跑验证：直连 `connect ECONNREFUSED` 命中；`socks5: CONNECT failed: connection refused`、`connect timeout (h:1)` 不命中。）
3. **`agentCache` 键不含凭据也不含超时**（proxy.js:166 `px:${type}:${host}:${port}:${insecure}`）：同 host:port 不同账号复用同一 agent，实际用**先建缓存那个渠道的凭据**；且 `proxy._timeout` 是建缓存时的快照（:165），热改 connectTimeout 对已有缓存无效。
4. **`https://` 代理串退化成明文 CONNECT**（config.js:36）：凭据明文发给代理。
5. **SOCKS5 恒用 ATYP=3**（proxy.js:83-85）：IP 目标也发域名串，部分代理会拒；同时把"不能本地解析"变成硬约束。
6. **转换端点丢客户端 query**（sync.js:138-181）：`?beta=true` 之类到不了上游，只有 Gemini `alt=sse` 被语义化重建。
7. **单实例 TLS 证书坏了退回明文**（server.js:534-550），pool 侧却 fail-closed（pool.js:139-143）。两条路径策略相反，不要统一成"退回明文"。
8. **面板 sid 与实例前缀共用第一段**，只靠长度区间（16-128 vs 1-32）区分（surface.js:14 / paths.js:8）。Rust 应显式分层：先 sid 形态 → 再保留字 → 再实例名，别复用同一正则族。
9. **`EP_LOGGED` 200 条上限**（server.js:83-88）只是日志节流，不是补全开关，别抄成限流。
10. **`/user` → 301 `/user/`**（server.js:142-144）：路由里夹着重定向，重写容易丢。
11. **顺序的隐含依赖**：补全必须在剥离之后、白名单之前（server.js:82 / :95）。挪任一处，`/health` 就能被重新打开，或 `/<inst>/chat/completions` 失效。
12. **`/v1alpha` 裂脑**：补全表认它（endpoints.js:47），白名单不认（server.js:95）→ `/v1alpha/models` 补成 `/v1alpha/models` 后 404。

## 7. 不确定，需确认

- **握手段是否真的无超时**：`req.setTimeout` 在自定义 Agent 的异步 `createConnection` 下何时开始计时，取决于 Node 把 socket 赋给 request 的时点。需确认 upstream.js:52 与 proxy.js:131-158 的交互——计时器若在 socket 赋值后才启动，则"握手无超时"成立，否则握手被 responseTimeout 兜住。
- **`pool.tlsOnly` 维护时点与 `panelAuth.readCached` 失效条件**：前者每次 reconcile 重建（pool.js:118），未见增量维护，需确认 pool.js:148-183 全部调用点、热删实例后 Set 是否残留；后者是 surface.js:30 判断 sid 归属的依据，失效策略需确认 panel-auth.js。
