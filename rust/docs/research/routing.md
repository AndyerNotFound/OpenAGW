# 路由与故障转移语义（Rust 重写规范基线）

来源：/workspace/OpenAGW 只读调研。行号对应调研时 HEAD 版本。标注 `[未覆盖]` 的条目其语义不在授权阅读的 9 个文件内，只给定位点，不给结论。

## 0. 覆盖范围

| 主题 | 权威文件 | 本文覆盖 |
|---|---|---|
| 候选集构造/轮转/粘性 | router.js:67-155 | 完整 |
| 渠道锁 / 熔断 | router.js:23-65 | 完整 |
| 重试循环、connRetry、delayMs、退避 | record.js:430-830 | **漏**，仅定位 |
| 错误码分类 | sync.js:101-103 | 已核对（见 §2.3） |
| 鉴权分支 | router.js:284-350 | 完整 |
| 限流 admit/settle | ratelimit.js 全文 | 完整 |
| 统计刷盘 / key 用量落盘 | pool.js:193-220, 250-271；router.js:352-374 | 完整 |
| credits 扣减时点 | record.js:596 | **漏**，仅定位 |
| 多实例入口路由 | pool.js:327-377 | 完整 |
| 复合 id | modelref.js 全文 | 完整 |

## 1. 目标渠道解析

1. **入口** `pickChannels(cfg, model, forceName, preferChannel)` router.js:67。返回 `[{ch, upstreamModel, forced?|once?}]`，第 0 个是本轮首选。
2. **第一刀：排除** router.js:68 `const chs = (cfg.channels||[]).filter(c => !_routeChannelExcluded(cfg,c))`。被锁或被熔断的渠道**在强制路由之前就被剔除**——强制指定一个已锁渠道会命中 router.js:79 的"渠道不存在，退回自动匹配"，而不是报错。
3. **强制路由** router.js:71-80。优先级 `x-agw-channel` header > `cfg.forceChannel`（forcedChannelName router.js:151-155，header 侧 `String(...).trim()` 后取真值）。`chs.find(c => c.name === forced)` 为**精确、大小写敏感**匹配，命中即返回单候选 `{forced:true}`，不参与轮转、不受权重影响。
4. **一次性路由** router.js:82-93。`cfg._onceChannel`（面板浮球设置，admin.js:1702）：**先置空再校验命中**（router.js:85 `cfg._onceChannel = null;` 在 84 行 find 之后、86 行 if 之前），所以渠道已删除时该信号被白白消耗。
5. **upstreamModel 三态**（同一表达式，router.js:75-76 与 87-88 与 103-104）：
   - `modelMap` 有该 key → `String(hit.modelMap[model])`（重命名后的真实名）
   - 无 modelMap 但 `models.includes(model)` → `upstreamModel = model`（原名透传）
   - 兜底 → `model || ''`
6. **候选收集两遍** router.js:100-115，顺序固定：先所有 modelMap 命中（cfg.channels 原序），再所有 models 列表命中（跳过已加的 `added` Set）。同一渠道两处都命中只出现一次，modelMap 优先。**排序含义**：modelMap 渠道在候选数组中天然靠前，轮转偏移对整个数组生效，因此"重命名渠道"会成簇。
7. **无命中兜底** router.js:118-122 `if (!candidates.length)` → 取 `c.default` 为真的渠道；没有 default 则**全部渠道**。全程无告警、无 404。未知模型名会被静默投到 default/全部渠道，upstreamModel 用原样字符串。
8. **轮转** router.js:128-137：
   - `cfg.routeRandom` 真值 → `Math.floor(Math.random()*len)`，每次独立，无状态。
   - 否则 round-robin：key = `model || '__nomodel__'`，`cfg._rr[key] = ((cfg._rr[key]||0)+1) % len`，**先自增后使用** → 某模型首次请求的 rot 是 1 而非 0（首个候选被跳过）。len=1 时恒为 0。
   - `rotated = candidates.slice(rot).concat(candidates.slice(0,rot))` router.js:137。
9. **权重/顺序**：不存在权重字段。等权、纯顺序轮转。顺序 = §1.6 收集序经 rot 旋转。
10. **粘性** router.js:140-146：`if (preferChannel)` 找到 `c.ch.name === preferChannel` 的位置，**仅当 `idx > 0`** 才 splice 到头部。idx===0 或 -1（不在候选集，例如该渠道刚好被锁/熔断）时不做任何事——偏好是"提权"，不是"复活"。粘性 key 的推导与传递在 record.js:436 `preferChannel` 实参处，**[未覆盖]**：粘性键是什么（session/prompt-cache 前缀）需在 record.js:400-436 确认。

## 2. 故障转移

### 2.1 候选集与"全废"行为
1. 排除项只有两类：`channelLocked` 与 `channelBroken`（router.js:63-65 `_routeChannelExcluded`）。
2. 若全部渠道被锁/熔断 → router.js:123 `if (!candidates.length) return []`。**没有"兜底放行最后一条"**，调用方拿到空数组，即全局不可用。Rust 重写必须显式决定是否保留这个硬语义（建议保留，但要有可观测指标）。

### 2.2 渠道锁 `channelLocked(ch, now)` router.js:23-31
- `at = Number(ch.lockAt)||0`，`until = Number(ch.lockUntil)||0`；两者皆 0 → 未锁。
- 配置侧已归一化：config.js:193-194 `lockAt: Number(ch.lockAt) > 0 ? Number(ch.lockAt) : null`（lockUntil 同）→ Rust 用 `Option<i64>` 而非 0 哨兵。
- 判据顺序：`if (at && t < at) return false` → `if (until && t >= until) return false` → 否则 **true**。
- 语义表：只有 lockAt（until=0）= 从 at 起永久锁直到手工解锁；只有 lockUntil（at=0）= 立即可锁到 until，到期自解；两者都有 = 半开区间 `[at, until)`。
- 无持久化解锁事件、无重试计数，纯时间窗。

### 2.3 熔断器（渠道级）router.js:34-61
- 状态存在 `cfg._breakerState[chName] = { fails: number[], until: number }`，**内存态、挂在 cfg 对象上**，配置热重载换 cfg 即清零（pool.js:231 每次 reload 新建 cfg）；`persistRuntimeCfg` router.js:260 会剥掉下划线字段，故永不落盘。
- `broken` 判据 router.js:37-38：`if (!s || !(s.until > 0)) return false; return now < s.until;` —— 无 half-open 态，冷却结束即刻满额放回。
- `breakerFail` router.js:41-55，前置门 router.js:42 `if (!(cfg.breaker && cfg.breaker.enable)) return;`
  - 参数钳制：`threshold = max(1, ||3)`、`win = max(1,||60)*1000`、`cool = max(1,||120)*1000`。配置侧默认值同源：config.js:141-145（`enable` 默认 **false**，threshold 3 / windowSec 60 / cooldownSec 120，`!(x>0)` 才补默认 → 显式 0 也会被改成默认）。
  - 记 `s.fails.push(Date.now())`，然后 router.js:49 `if (s.fails.length > thresh*3) s.fails = s.fails.slice(-thresh*2)`（软上限，非精确窗口）。
  - 触发 router.js:52 `if (recent >= thresh && !(s.until > now))` → `until = now + cool`。注意 `!` 的存在：**冷却中再失败不延长冷却**；但失败记录继续累加，冷却刚过期时窗口里往往已满，下一次失败会立刻二次跳闸。
- `breakerReset` router.js:57-61 只清 `fails=[]`，不动 `until`——成功不会提前解除冷却。
- 调用点（record.js，[未覆盖] 上下文）：reset 在 record.js:584；fail 在 record.js:674 / 690 / 711 / 782，四处 = 至少四类失败路径（连接错误、上游 4xx/5xx、同渠道重试耗尽、流中断之类，需在 record.js:560-800 逐一确认）。

### 2.4 同渠道重试 vs 跨渠道换源（已定位，语义部分待复核）
- sync.js:101 `RETRYABLE = new Set([401,403,408,409,425,429,500,502,503,504,529])` → **跨渠道切换**集合（passthrough.js:96 用它判 `attempt < candidates.length`）。
- sync.js:103 `SAME_RETRYABLE = new Set([408,429,500,502,503,504,529])` → **同渠道 connRetry** 集合（record.js:709）。
- 差集 `{401,403,409,425}` 是关键结论：鉴权/权限/冲突类错误**只换渠道、不在同渠道重试**；408/429/5xx 先同渠道重试（慢启动、瞬时 5xx），耗尽再换。
- 重试次数：`cfg.connRetry` 默认 2（config.js:103），config.js:102 注释限定其作用域 = **连接级错误（socket hang up 等），0 = 关闭**；消费点 record.js:653 `const maxConnRetry = Math.max(0, Number(cfg.connRetry)||0)`。跨渠道次数与候选长度绑定（passthrough.js:96 `attempt < candidates.length`），record.js 侧上限 **[未覆盖]**。
- `delayMs`：每渠道字段，钳制 `Math.min(120000, Number(ch.delayMs)||0)`（record.js:649、config.js:192 `Math.max(0,...)`）；语义是**请求发出前排队**，同渠道并发经 `_gate` 链串行化（record.js:648 注释），**不是失败退避**。真正的退避策略 **[未覆盖]**，需在 record.js:800-830 确认是否存在指数退避。

## 3. 鉴权与配额

### 3.1 `checkAuth(cfg, req, query, opts)` router.js:319-350
1. **取值顺序** router.js:321-323：`Authorization` 必须以字面 `'Bearer '` 开头（大小写敏感，`slice(7).trim()`）→ 否则 `x-api-key` → `x-goog-api-key` → `query.get('key')` → `''`。全用 `||`，空串落到下一项。
2. **无 `sk-` 校验**：前缀只在签发时加（router.js:254 `'sk-' + randomBytes...base64url`）。鉴权是比较字符串全等（router.js:332 `k.key === presented`），任何形态都能通过，只要与卡密一致。
3. **本实例命中** router.js:332-339：`keyCardError` → 401/429；`branchError` → 403；通过则返回 `{ok:true, userKey, keyOwner:cfg, admin: uk.role === 'admin'}`。
4. **跨实例命中** router.js:340-346 → `findCrossInstanceKey` router.js:298-315：按 `state.CUR_POOL.instances` 插入序遍历，跳过 `c === cfg`，全等匹配卡密。分支：
   - `keyCardError` 命中 → **立即返回该错误**，不再找后面的实例（顺序敏感：一张过期的卡在 A 实例会挡住它在 B 实例的合法使用）。
   - `allowsBranch(uk, target)` 不通过 → 记 `denied` 后 `continue`（继续找别的实例）。
   - 找到 → `{ok:true, userKey, keyOwner:c, admin:...}`。
   - 谁都不允许 → 返回**最后一条** denied（router.js:314，`denied` 被覆盖）。
5. **全部落空** router.js:349 → `401 invalid key`。实例没有卡密也是 401（router.js:348 注释）。
6. **admin vs user**：鉴权路径完全一致，唯一差别是返回的 `admin: uk.role === 'admin'` 布尔（router.js:338、345），分支判断在调用侧（record.js/server.js，[未覆盖]）。
7. **分支白名单** `branchError` router.js:326-330：`opts.anyBranch` 为真直接放行（`/v1/branches` 发现端点专用，router.js:317-318 注释）；否则 `permissions.allowsBranch(uk, cfg._name||'default')`。
8. **`keyCardError` router.js:284-293** 三分支：`enable === false` → 401；`expiresAt` 能被 `new Date()` 解析且 < now → 401（解析失败静默放行）；`quotaTokens > 0 && (usedTokens||0) >= quotaTokens` → **429**（额度耗尽用 429，不是 402）。`quotaTokens <= 0` = 不限量。
9. **channels / models 白名单不在此处**：router.js:282-283 注释明说 model/provider/instance 白名单在请求路径 record.js 里按"已知目标渠道"执行；本文只在 `/v1/models` 侧看到 `permissions.filterChannels` + `allowsModel`（router.js:435-439）。**重写时注意：`checkAuth` 通过 ≠ 有权访问最终选中的渠道。**

### 3.2 限流 `ratelimit.admit / settle`
1. `admit(uk, estTokens)` ratelimit.js:54：无卡或无 key → `{ok:true, reservation:null}`；`limitOf` 把非正数归 0 = 不限（ratelimit.js:15-18）；rpm/tpm 都为 0 → 直接放行。
2. 桶按 **`String(uk.key)`** 建（ratelimit.js:60），键是卡密字符串 → 同一卡密跨实例共享窗口；两张卡密字面相同也会共享。
3. **窗口** 60s 滑动，prune 用 `<= cut`（ratelimit.js:28-29）。GC 每 5 分钟，空且闲置 > 2 窗口才删（ratelimit.js:120-126）。
4. **RPM 先判** ratelimit.js:63 `if (rpm && b.req.length >= rpm)` → 429，`retryAfter = max(1, ceil((最早请求+窗口-now)/1000))`。
5. **TPM** ratelimit.js:71-87：`est = clamp(round(estTokens), 0, 200000)`；
   - `est > tpm` → 直接 429、`retryAfter:60`（单请求预估就超过整分钟配额，永不排队）；
   - `used + est > tpm` → 429，`retryAfter` 由 `tpmWaitMs` 累加最老条目直到够额得出（ratelimit.js:44-51）。
6. **计入只在放行分支**：rpm `b.req.push(now)` ratelimit.js:89；tpm `entry = {t:now, n:est}` ratelimit.js:91。`reservation = {key, entry, est}`。
7. **结算** `settle(reservation, actualTokens, ok)` ratelimit.js:96-105：
   - `ok === false` → `b.tok.splice(idx,1)` **只释放 TPM，RPM 名额不退还**（不一致，见 §7）。
   - 成功且 `actual > 0` → `entry.n = actual` 原地改；`actual === 0` → **保留估算值**。
   - `actual` 不钳制到 `MAX_EST_TOKENS` 也不钳到 `tpm`，一次超大会把窗口顶穿。
8. **调用点** `ratelimit` 被 admin.js / record.js / server.js 引入；`admit` 在请求准入、`settle` 在用量回收，具体行号 **[未覆盖]**，需在 record.js 内 `admit(` / `settle(` 定位（重要：是否在 `checkAuth` 之后、`pickChannels` 之前）。

### 3.3 余额/credits 扣减
- 唯一可见的写入点：record.js:596 `urlInfo.userKey.usedTokens = (urlInfo.userKey.usedTokens||0) + usageCapture.input + usageCapture.output` —— 按 input+output 累加；`breakerReset` 在 record.js:584（同一段代码附近）。是否确属"只在成功路径" **[未覆盖]**，需确认 584-596 的控制流。
- 失败是否回滚：**[未覆盖]**。ratelimit 的 TPM 明确回滚（ratelimit.js:102），但 `usedTokens` 的回滚点未在授权文件内看到；需确认 record.js:560-620 是否存在失败回退或"只在拿到 usage 后记账"。
- 落盘：`_keyUsageDirty` 脏标记 + 30s 全局定时器（router.js:371-374）→ `log/keyusage-<inst>.json`（router.js:354），内容仅 `{usedTokens, name}`（router.js:367）。热重载取 `Math.max(旧, 新)`（pool.js:252-255）保证配额不回退。
- 后台加额度 = **反向减 usedTokens**（router.js:385 `usedTokens = max(0, usedTokens - tokens)`）。

## 4. 计费/统计写入点

1. **统计对象** `cfg._stats` 由 pool.js:256 建立（热重载复用旧对象，计数器不清零）；冷启动时从 `stats-<inst>.json` 恢复 requests/errors/retries/byChannel/byKey/byModel/daily/hourly/minutely（pool.js:257-270）。
2. **刷盘** `flushStats` pool.js:197-212：写 `stats-<inst>.json`，先写 `.tmp` 再 `rename`（原子）。字段白名单见 pool.js:202-207——**`recent` 不快照**，重启丢失。
3. **周期** `setupStatsFlush` pool.js:213-220：`statsFlushMin` 未设或 ≤0 = **关闭**；否则 `max(0.2, min)*60000`。
4. 逐请求的 `_stats.requests/byChannel[...]/daily[...]` 自增点、以及失败请求是否计入 `errors`，全在 record.js（[未覆盖]）。可确认的是：`retries` 计数器存在（pool.js:204），说明**重试次数是独立累计的**，不与 requests 合并。

## 5. 多实例入口路由（pool.js）——请求进网关的第一跳

1. `poolRoute(pool, req, p)` pool.js:334：先看 `req.socket.localPort`；`!= mainPort && != mainTlsPort` → 兼容端口直连，`pool.portOwner.get(lp)` 反查实例；查不到 → 404（pool.js:345）；实例停用 → 503，但面板路径例外（pool.js:341）。
2. 主端口看前缀 `/^\/?([A-Za-z0-9_-]{1,32})(?=\/|$)/`（实际 pool.js:347 `^\/([A-Za-z0-9_-]{1,32})(?=\/|$)`）且不在 `RESERVED_PATHS`：
   - 实例存在 → `tlsBlocked` 检查（pool.js:327-331：TLS-only 实例走明文 → **400**，不静默降级）→ 返回 `path` 已剥掉实例段（pool.js:367）。
   - 实例不存在但首段是 API 端点头且 `completePath(p) !== p` → 落到 default 并补全路径（pool.js:356-361）；否则 404（pool.js:362）。
3. 其余全部 → default；`default._disabled` 时 503（面板路径例外）。
4. **可疑点**：`poolHandler` pool.js:184-188 把 `state.CUR_CFG` 传给 `server.handleHttp`，而不是 `poolRoute` 返回的 cfg。若 handleHttp 不自己重新路由，多实例并发下 `CUR_CFG` 就是全局竞争点。**不确定，需在 server.js 的 handleHttp 入口确认。**

## 6. 复合 id `instance:channel:model`（modelref.js）

1. `tokenize` modelref.js:25-27：`trim().replace(/\s+/g,'-')`，**只作用于 instance/channel，model 永不改写**（modelref.js:24）。
2. `makeRef` modelref.js:30-34：任一段为空 → 返回 `''`（调用方视为"无引用"）。
3. `parseRef` modelref.js:45-52：第一个 `:` 在 `i>0`；第二个在 `j>i+1`（不允许空 channel）且 `j < len-1`（不允许空 model）；**model 取 `t.slice(j+1)` 全余下部分**，故模型名里含 `:` 安全。不合格返回 `null` → 调用方按普通模型名处理（容忍规则）。
4. `channelMatch` modelref.js:57-64：三级放宽——全等 → 忽略大小写 → 去掉 `[\s_-]+` 后比较，且 `norm(a).length > 0` 防止 `'-'`/`'_'` 归一化成空串互相匹配。
5. `buildRefs` modelref.js:75-136：
   - 先按 `(instance,channel,model)` 去重（`seen`，modelref.js:113-116），model 来源 = `ch.models ∪ Object.keys(ch.modelMap)`（modelref.js:109-111）。
   - **只有冲突名**（同名出现次数 > 1，modelref.js:122）才输出复合 id，其余保持原名 → 向后兼容。
   - 复合 id 段名 = `tokenize(name)`，**但 token 冲突时回退原拼写**：`instLabel`/`chLabel` modelref.js:95-99，冲突指两个不同实例名 tokenize 后相同（`instTok` 值被置 null），或同实例内两个渠道名 tokenize 后相同（`chTok` 键为 `instToken\0chToken`）。
6. `filterEntries` modelref.js:140-151：无卡 → 全过；`models`/`groups` 都为空 → 全过；否则 `models` 需命中 `e.id **或** e.plain`（modelref.js:147，复合名与原名都算合法白名单条目），`groups` 走 `groupIndex.matches(e.plain, gs)`；**`groupIndex` 缺失时默认 `true`**（modelref.js:148）→ 有 groups 白名单但索引没传 = 白名单失效。
7. `/v1/models` 实际调用 router.js:435-436：先 `permissions.filterChannels(userKey, cfg.channels)`，再 `modelref.buildRefs([{name: cfg._name, channels}])`——**数组只含当前实例**，所以冲突检测是"实例内"的；modelref.js:5-8 头注释描述的"站点级跨实例同名词"在这条调用路径上并不成立（每个实例是独立 HTTP 端点，但语义描述已偏离）。最后 `allowsModel(userKey, e.id, e.plain)` 再过一遍（router.js:438）+ `new Set` 去重（router.js:437）。

## 7. 重写时不能照抄的坑

1. **`_rr` 是普通对象，key 来自客户端可控的模型名** router.js:133-134。`model='__proto__'` 或 `'constructor'` 时 `cfg._rr[key]` 撞原型链：`(Object.prototype||0)+1` → NaN → `Math.floor/slice(NaN)=0`，表现为该模型永不轮转；同时 `_rr` 随模型名无限增长（无淘汰）。Rust 用 `HashMap<String,u32>` 并考虑 LRU 上限。
2. **round-robin 先自增后用** router.js:134：首次请求跳过第一个候选。照抄会把"冷启动偏移 1"当成特性写进测试；要么显式保留并写进测试，要么改成取模后再自增（会改变现有流量分布）。
3. **强制路由也受锁/熔断过滤** router.js:68 早于 71-80：`x-agw-channel` 指向已锁渠道 = 静默降级到自动匹配 + 一行 `logErr`，不返回错误。Rust 里"强制"应当是显式错误或显式豁免，别继承这个静默。
4. **未知模型静默兜底** router.js:118-122：无 logging、无 404。且 `upstreamModel = model || ''` 会把 `''` 直接拼进上游请求体。Rust 侧建议 `Option<&str>` 显式表达，缺模型名时拒绝而非发空串。
5. **哨兵 key `'__nomodel__'`**（router.js:133）会与真实模型名 `__nomodel__` 冲突，共享计数器。
6. **`_onceChannel` 的三重问题**（router.js:82-93）：放在全局 cfg 上 → 任一请求都能消耗别的请求的信号；先清后用 → 失效信号被烧掉；非原子 → 并发下可能两个请求都命中（JS 单线程内不会，但 await 之间会）。
7. **`modelMap` 值为空串时不回退**：router.js:75-76 三元只判 key 是否存在，`String('')` 仍是 `''`，接口会拿空模型名发上游。用 `hasOwnProperty` 而非真值判断是刻意的（要支持显式空值），但下游没校验。
8. **熔断器无 half-open** router.js:34-39：`until` 到点即全量放回，没有试探请求，恢复瞬间可能被并发打满。照抄等于放弃 half-open，Rust 重写值得单独设计（但会改变线上行为，需产品确认）。
9. **`!(s.until > now)` 语义** router.js:52：冷却期内再失败不延长冷却。这条必须原样保留，否则长时间故障下渠道永不恢复。
10. **`fails` 软上限 `slice(-thresh*2)`** router.js:49：窗口计数在长期失败下会低估（数组被截断后 `recent` 偏小）。Rust 用 `VecDeque<Instant>` + 按窗口弹出即可，别复制这个截断。
11. **熔断状态挂 cfg 对象**，热重载清零（pool.js:231 新建 cfg）。重载频率高的部署里熔断永远攒不满。Rust 应把 breaker 状态放进与配置生命周期解耦的运行时表。
12. **`checkAuth` 的 `k.key === presented` 非常量时间**（router.js:332、304）对比 surface.js:31 `panelAuth.safeEqual`。Rust 侧用 `subtle::ConstantTimeEq` 或先 hash 再比。
13. **`query.get('key')` 支持 key 走 URL**（router.js:323）→ 日志/代理泄漏面。保留则必须在 access log 里脱敏。
14. **跨实例查找短路** router.js:306-307：先遇到的实例只要卡密状态异常（禁用/过期/超额）就立刻返回错误，**不再尝试其他实例**。依赖 `Map` 插入序 = 配置文件加载序（pool.js:291 `files.sort()`）。Rust 若用无序 HashMap 遍历，行为直接变质。
15. **`checkAuth` 不等于路由授权**（§3.1.9）：白名单执行点在别处，重写时容易漏。
16. **429 一码两义**：额度耗尽（router.js:291）、RPM/TPM（ratelimit.js:66/75/83）、上游真实 429 全走 429。客户端无法区分"配额没了"与"限流"。Rust 建议用不同的 error code 字段区分，HTTP 状态保持一致。
17. **TPM 释放但 RPM 不释放**（ratelimit.js:89 vs 102）：失败请求白吃一个 RPM 名额。要求"失败不惩罚"就必须两处都回滚，但 `b.req` 元素是裸时间戳、没有身份，`settle` 目前无从定位。Rust 里把 rpm 条目也做成可定位对象。
18. **成功但 usage=0 时保留估算值**（ratelimit.js:104 `if (actual > 0)`）：上游不报 usage 的渠道会一直按预估值计费。这是刻意的偏保守策略，别顺手"修"成 0。
19. **`groupIndex` 缺失 → 白名单失效为 true**（modelref.js:148）：默认值方向反了，是 fail-open。
20. **`permissions.allows` 空数组 = 全放行**（permissions.js:34 `p.length ? anyMatch : true`），三处白名单均如此（permissions.js:37-47）。fail-open 是设计选择（permissions.js:8-10 注释），Rust 类型上建议用 `Option<Vec<Pattern>>` 区分"未设置"与"设置为空"。
21. **`wildMatch` 是 glob→RegExp 重编译**（permissions.js:17-19、router.js:159），每次调用都编译一次，且 pattern 里 `.` 等被转义但 `*` 之外无其他通配。高 QPS 下是热路径；Rust 用预编译 `regex::RegexSet` 并缓存。
22. **`poolHandler` 用 `state.CUR_CFG` 而非路由结果的 cfg**（pool.js:185）：见 §5.4，[未确认]。

## 8. 待确认清单（都是阻塞 Rust 规范的硬缺口）

1. record.js:430-830 —— 重试主循环：次数上限、`attempt` 与候选索引的对应、是否重排候选、失败后是否跳过已试渠道。
2. record.js:560-800 —— 四类 `breakerFail` 的具体错误分类，以及哪些分支属于"同渠道重试"、哪些"换渠道"。
3. record.js:800-830 —— `delayMs` 的 `_gate` 串行实现与是否存在指数退避 / `Retry-After` 采纳。
4. record.js:400-436 —— `preferChannel` 粘性键的构造（session / prompt-cache 前缀）。
5. record.js:560-620 —— `usedTokens` 扣减是否只发生在拿到 usage 的成功路径，失败是否回滚。
6. record.js 中 `admit(` / `settle(` 调用点相对 `checkAuth`、`pickChannels` 的顺序。
7. server.js `handleHttp` 首个参数是否就是最终实例（§5.4）。
8. `cfg.breaker.windowSec` 与 `_stats.minutely` 是否有配置校验 / 上界（config.js:190 附近）。
