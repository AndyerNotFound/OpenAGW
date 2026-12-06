# 流式转发与记录：Rust 重写规范

> 基线 commit `a7c9ffd`。范围：`sse.js` `pipe.js` `record.js` `hot.js` `logfile.js` `redact.js` `redact-cache.js`（只读，未改动）。
> 三类 `[范围外]` 引用已标注：`test/*.js` 回归断言（本次任务点名要求核对）、`util.js:40` 的 `utf8()`、`convert.js` 行号（仅 grep 定位，未通读）。
> 未标注的结论均在这 7 个文件里逐行核对过。行号为当前工作区行号，符号名一并给出以便重定位。

## 1. SSE 解析器 `SSEParser`（sse.js:29）

**输入与解码**
- `push(chunk)`（sse.js:49）：`Buffer|Uint8Array` 走 `StringDecoder('utf8').write()`（52），`string` 视为已解码（53）。**一个流只允许一条解码层**。
- 首块解码为空时立即 return（54），`started` 不置位 → BOM 被切成 1+2 字节也不会漏剥（55-58：`text.charCodeAt(0) === BOM` 则 `slice(1)`）。
- `end()`（62）：补 `decoder.end()` 的尾字节（65-68）→ 补发 `pendingCR`（69）→ 补发无换行结尾的半行（70）→ 无条件 `_dispatch()`（71）。**上游最后一帧没有空行也必须出事件**。

**切行 / 半行缓冲**（`_feed`，sse.js:74）
- 单趟扫描 UTF-16 code unit（99-116）：`LF` 断行；`CR` 断行并吞紧随的 `LF`；`CR` 落在块末则 `pendingCR = true`（111-113），下一块首字符为 `LF` 时先跳过再断行（93-97）。LF / CRLF / 被 TCP 劈开的 CRLF 全由这一个状态覆盖。
- 半行累积在 `this.line`（117-119）；空行触发 `_dispatch()`（153）；`hasFields` 与 `dataLines` 皆空时 `_dispatch` 直接返回（175），连续空行不产生空事件。

**字段语义**（sse.js:161-171）
- 首个 `:` 前为字段名，之后为值，剥掉**一个**前导空格（165）；无 `:` 时 `field = line, value = ''`。
- `data`→`dataLines.push(value)`（166）；`event`→`eventName`（167）；`id` 仅当值不含 `\u0000` 才接受（168）；`retry` 仅 `^\d+$` 才接受并转 Number（169）。
- 其他字段名与裸行不进语义，但仍进 `fieldLines`（170）并置 `hasFields`（171）→ 会出现在 `raw` 中。
- 注释行（`:` 开头，154-157）：回调 `onComment(line + '\n')`，**不进 `fieldLines`、不进 `raw`**。

**单行长度上限**
- `MAX_SSE_LINE = 8 * 1024 * 1024`（22），单位是 `line.length` 即 **UTF-16 code unit，不是字节**。
- 两处检查须同时保留：累积时（119）→ `_dropRunawayLine()`（123）；整行直接超限时在 `_emitLine` 做**同一套清场**（141-150），注释写明"结果不依赖 TCP 分片方式"。
- 超限动作 = 清空 event/data/id/retry/hasFields + 置 `dropping`，随后吞掉该物理行剩余字节直到 `LF` 或 `CR`（79-91），防碎片变成新字段行。只 `logErr`，不抛（133/150）。

**多 data 行合并 / raw**
- `data: dataLines.join('\n')`（179），符合规范，且保留 `dataLines` 供无损转发。
- `raw = fieldLines.join('\n') + '\n\n'`（182-183），无字段时为空串。**这是重建而非原始字节**：行尾统一 LF、注释与 BOM 已丢、`data:foo` 不会补空格。

**[DONE]**
- 解析器不特殊处理，它就是普通 data；判定在 `isDoneEvent`（245）`ev.data.trim() === '[DONE]'`。消费点：pipe.js:56、record.js:300。

**`SSEDecoder` 宽容解码**（sse.js:204，保留旧 `onData(string)` 契约）
- 1 行 → 原样发（215）；多行：合并后 `jsonish` → 发合并串（217）；否则**每个非空行**都 `jsonish` → 逐行分别发（218-226，容忍上游漏空行把多个 JSON 挤成一个事件）；否则发合并串（227）。
- `jsonish`（195）：trim 为空 false、`[DONE]` true、首字符非 `{`/`[` false、其余试一次 `JSON.parse`。

**UTF-8 被切断**
- `[范围外] util.js:40`：`utf8()` 返回一个闭包包着的 `StringDecoder('utf8')`；注释：per-chunk `toString('utf8')` 在多字节字符被劈开时产出 U+FFFD。
- 两种接法：pipe.js:21 **Buffer 直接喂 SSEParser**（用解析器自带 decoder）；record.js:180+300 先 `u8(c)` 再 `dec.push(string)`（解析器内 decoder 空转）。
- `[范围外] test/utf8_split_test.js:69-71`：劈包点落在 3 字节汉字中间，断言两条腿都无 `\uFFFD` 且后端收到的 body 与客户端发出的逐字节相同。
- Rust：自建 `Utf8ChunkDecoder`，保留最多 3 字节尾残再解码；**禁止**每块 `from_utf8_lossy`。

## 2. 流式管线：上游 SSE → canonical → 客户端方言

**路径判定**（record.js:101-106）
- `direct`（同 wire）→ 裸转发 / 改写管道（record.js:154-256）；非 direct → 跨格式转换（record.js:258 `// Cross-format conversion`）。
- `rewritePipe = !!(rpInc.length || (stream && ctSse))`（106），`ctSse` = 上游 `content-type` 含 `event-stream`（105）。**同方言 SSE 即便零替换规则也必须过事件管道**。

**canonical 事件词汇**（从消费侧确认：record.js:287-290）
- `{type:'text', t}` `{type:'reasoning', t}` `{type:'tool_start', i, name}` `{type:'tool_delta', i, s}` `{type:'start'}` `{type:'usage'}` `{type:'end'}`。
- 生产侧在 `[范围外]` convert.js：`UpstreamStreamParser`(968)、`ResponsesStreamParser`(310)、`makeWriter`(1070)、`makeResponsesWriter`(1213)。
- 逐事件的 delta 文本 / tool_calls 增量 / thinking 渲染 / usage 帧 / finish_reason 映射——**这 7 个文件里只有"事件被交给 writer"这一层，渲染细节不在本范围**。不确定，需确认 convert.js:1070-1212（`makeWriter` 全函数）与 1213+（`makeResponsesWriter`）。
- 本文件可确认的只有**顺序与累积约束**，见下。

**必须跨事件累积的状态**
- `lastEventName` / `lastEventId`（pipe.js:37-38 → 57-58）：重写某帧时若该帧无 `event:`/`id:`，沿用上一帧的值（`serializeEvent` 调用在 50/78）。
- `sawDone`（27）：见的 `[DONE]` 被吞掉（56），收尾时补发一次（163）。
- `respDist.{reasoning,text,tool}`（record.js:486 → 287-290）：流式下由 `writer.onEvent` 逐事件累加，`__settle` 里读（`__settle` = record.js:115）。
- `usageCapture.{input,output,cached,reasoning}`（485）：**只在流结束时**从 `parser.usage` 一次性取（direct 分支 194-197；转换分支 319-322）——usage 帧必然在末尾。
- 隐私过滤缓冲：`textF`/`reasF`/按 tool index 的 `toolFs`（redact.js:98-99、118-119），跨事件持有，只在 `end` 或非增量事件时 flush。
- `firstWriteAt`（record.js:488-492）：包了 `res.write`/`res.end` 只记时间戳，不改内容，用于 TTFB。
- 反向：**没有任何状态跨请求共享**。每个流新建 pipe / writer / decoder；`redact` 的缓存是跨请求的（见 §5），但那是按内容寻址的，不携带流内状态。

**顺序保证**
- 非增量事件（`start`/`tool_start`/`usage`）前，先 flush 文本/推理缓冲再转发（redact.js:122）；`end` 则 `flushAll()` 后原样转发（120）。Rust 端必须保住"先 flush 旧缓冲，再发结构性事件"。

## 3. 直通管道 `makeDirectPipe`（pipe.js:20）

**三种分支**
- `!isStream`：整包累积，结束才改写（`handleNonStreamEnd`，92-104）。
- `isStream && !isSSE`（上游标成 text/plain 或 ndjson）：按 `\n` 切行，切不完整的留在 `buf`（`push` 122-150）；`MAX_LINE_STREAM = 8MB`（7），超限丢弃该行（136-141）并置 `droppingLine`（144-147）。
- `isStream && isSSE`：交给 `SSEParser`（88-91），逐事件 `handleSSEEvent`（53-85）。

**何时字节级直通，何时改写**
- 零替换规则（`!rpInc.length`）：直接写 `ev.raw`（72），不 `JSON.parse`。但多 data 行时会先递归拆成单行子事件（61-70），子事件 `raw:''` → 走 `serializeEvent` 重新序列化 → 混合多行事件并非逐字节相同。
- 有规则且 `safeParse` 失败：对每条 data 行做 `rpApplyText` 后重建（78）。
- 有规则且解析成功：`rpWalk(j, rpInc, 0, true)`（82）→ 成功则 `writeEventObj`（47-51，保留 event/id/retry，data 用 `JSON.stringify` 重写）；失败则回退 `ev.raw`。
- 非 SSE 结束分支：`handleNonStreamEnd` 里 `dirty` 只要 `rpInc.length` 就置 true（99-104）→ **有规则必重新 `JSON.stringify`**，即使一条都没命中。

**[DONE] 收尾**
- SSE：`if (appendDone || sawDone) write('data: [DONE]\n\n')`（163）——`appendDone=false` 但上游发过 `[DONE]` 时也会补一个（因为它被 56 吞掉了）。
- 行流：`if (appendDone && !sawDone)`（160）。
- `appendDone` 由调用方给：`clientFormat === 'openai'`（record.js:233）；pipe 侧默认值是**补**（pipe.js:23 `const appendDone = !(opts && opts.appendDone === false)`），不传就会补。`[DONE]` 是 OpenAI 专有，其他方言不得追加。
- `end()` 幂等（156-157），自己 `res.end()`（167）——**收尾与关闭都在管道内**，外部不得抢先 `res.end()`（record.js:229-233 注释：抢跑会让后续写入变成 write-after-end，尾部字节丢掉）。

**gzip / deflate / brotli**
- **这 7 个文件里没有任何解压代码**：`zlib` 只被 `module.exports` 原样再导出（record.js:814 等），没有 `createGunzip/createInflate/createBrotliDecompress`。
- 全仓库 grep `accept-encoding` 只命中 admin.js:2390-2397（面板自身响应），`sync.js`/`upstream.js` 未设置请求头 → 依赖"上游默认不压缩"。
- 结论：**直通路径不做内容解码**；一旦某上游对 `text/event-stream` 压缩，SSE 解析器看到的是压缩字节，静默产出垃圾/零事件。不确定，需确认 `upstream.js` 构造请求头处是否有隐式 `Accept-Encoding`；Rust 端应显式发 `Accept-Encoding: identity` 或实现解码层。

**backpressure**
- `write()` 记录 `lastWriteOk = res.write(s)`（43），`push()` 返回 `wroteSincePush ? lastWriteOk : true`（行流 149 / SSE 152）——**本次 push 没有写就返回 true**，这是 2026-11-09 的修复（30-36 注释：旧实现返回上一次的 `false`，导致上游被 pause 而 `drain` 永不触发，3MB 流在 382KB 处挂死 180s）。
- 调用方：`ok = pipe.push(c)`；`ok === false` → `upRes.pause()` + `res.once('drain', resume)`（record.js:237-247）；转换分支同构（convPaused，181-189 / 304-311）。Rust：`push` 的签名必须是"`Result<(),WouldBlock>`"这类**逐次**语义，别退化成"上一次写的状态"。

**客户端断开 → 取消上游**（record.js:144-151）
- `killUp()`：`upReq.destroy()` + `upRes.destroy()` + `__settle(499, '客户端断开, 已取消上游')`，用 `clientGone` 保证只跑一次。
- 触发：`res.on('close')` 且 `!res.writableEnded`（150）、`req.on('aborted')`（151）。`res.on('error')` 直接吞（153，注释：写已断开的响应曾以 uncaughtException 打死进程）。
- 上游 `close`（没有 `end`）→ `finishPipe()`（248-249），仍走管道收尾补 `[DONE]`。
- 上游发了 `[DONE]`/`finish_reason` 却不关连接 → `__armForceEnd` 2500ms 后强制 `__settle` + 关闭（128-140），有管道时 `__forceEnd` 被改指 `finishPipe`（236）。

## 4. 记录与日志

**一次请求的记录字段**（`finalizeRecord`，record.js:494-512；对象在 502-509）
- `id, time, instance, format, model, channel, status, duration, inputTokens, outputTokens, request, response` — 共 12 项。
- `status: recState.status || (recState.clientGone ? 499 : 200)`（507）：没人 settle 过就用 200/499 兜底。
- `request` 是 `JSON.stringify(body)` 再 `safeParse` 回来的对象（509），超过 `maxChars` 截断并加 `…[截断]`（501）；`response` 是客户端实际收到的字节累积后截断（499）。
- `inputTokens/outputTokens` 来自 `usageCapture`（508）——**注意 `cached` 与 `reasoning` 进了 `usageCapture` 但没写进记录**，只进 stats。

**流式响应如何在结束后补齐 usage**
- 流内的 parser 只负责收集：`dec.end()` → `parser.finish()` → 再从 `parser.usage` 拷到 `usageCapture`（194-197 / 319-322），随后 `__settle(status)`。
- settlement 恰好一次（`__settled` 闸门，114-118）；`__settle` 里清 `__doneTimer`、`logDone(status)` 用 try 包住（119），注释：settle 抛异常会打断 emit 循环，导致下游收不到结束标记、stats 出现"1 请求 0 token"的幽灵记录。
- 记录落盘用 `setImmediate` 延迟一拍：`res.end()` 之后（529）、`close` 之后（537-543）各一次，因为有的路径先 `res.end()` 再 `__settle(status)`（526-528 注释），同步 finalize 会把 200/502 记成 499。`recFinalized` 保证幂等。

**内存上限 / 落盘时机**
- 记录正文：`recMaxChars`（474，默认 200 000，或 `record.maxChars`），`recCap = recMaxChars + 1024`（514），`collect` 超限即 `recTruncated = true` 并停止追加（515-521）。**没有队列**，就是一条字符串 + 截断标记。
- 落盘：`writeRequestRecord`（46-64）——有 `recCfg.server` 时异步 POST（`postRequestRecord`，86-99，timeout 10s、失败只 log）；否则 `fs.appendFileSync` 直接同步追加到 `log/requests-<inst>.jsonl`。
- 轮转：写入前若文件 > 5MB，从 `length - 2MB` 处找第一个 `\n`，只保留其后内容（54-62）——按行对齐，绝不切半个 JSON。
- 其他内存边界：`stats.recent` 上限 200 行（479）；`stats.hourly` 保留 7 天小时桶、`stats.minutely` 保留 240 分钟桶，`BUCKET_SLACK = 16` 避免每次请求重排（34-44）；`stats._inflight` 按 `Date.now() - t > 120000` 清理（465，注释写"10 分钟"与 120 000ms 不一致）。
- 上游错误体：转发用 `capCollect(upRes, UP_ERR_BODY_MAX=2MB)`（69），只记日志用 `UP_ERR_TEXT_MAX=8KB`（70），截断时响应加 `X-AI-Gateway-Truncated: 1`（record.js:766/790）。

**网关日志文件**（logfile.js）
- 只在 `AGW_LOG_FILE` 存在时安装（11-16 注释），否则退回 stdout。
- 缓冲：`write()` 进 `chunks` 累计 `pending`，达 `bufferBytes` 立刻 flush，否则 `schedule()` 1 秒后 flush（51-55、130-138）；timer `unref()`。
- 轮转：flush 后 `size > maxBytes` 才 `rotate()`（126）——**先写后轮转**，文件可能超出 `maxBytes` 约一个 `bufferBytes` + 一行。`rotate` 保留最新 `maxBytes/2`，从 `size - keep` 处读，切到第一个 `\n` 之后，`ftruncateSync` + 重写（86-108）。`read.start > 0` 时才丢首半行，故字节偏移落在多字节字符中间产生的 U+FFFD 会被一并丢掉。
- 上限：`DEF = {maxBytes: 8MB, bufferBytes: 64KB}`，`RANGE` 夹逼（20-21、35-49），`bufferBytes = min(bufferBytes, maxBytes)`（43-47）。配置热改只调尺寸、fd 不动（79-84）。
- 打开方式 `'a'`（68）：轮转是原地截断，append fd 永远写当前末尾，不会持有过期偏移（57-58 注释）。

**热重启 drain**（hot.js）
- `ENABLED = AGW_HOT === '1'`（11）；`DRAIN_MAX_SEC` 默认 600s（12），`READY_TIMEOUT_MS` 默认 30s（13），`FLUSH_TIMEOUT_MS = 5000`（14）。
- 在途计数：`track(req, res)`（29-36）在 `handleHttp` 顶部每次请求 +1，`res` 的 `finish`/`close` 各减 1（用 `done` 幂等）；draining 期间且未发头则加 `Connection: close`。
- 换血序列（master，`primary` 41-122）：`SIGUSR2` → 给 serving 发 `agw:flush` → 收到 `agw:flushed`（或 5s 超时）→ fork 新 worker → 收到 `agw:ready` 且 `w === pending` 才算数 → 通知旧 worker `agw:drain`。
- 排水（worker，`startDrain` 146-166）：`cluster.worker.disconnect()`（151）停止接新连接；每 250ms 一轮（153）调 `closeIdleConnections()`（154）；`active <= 0` 累计两次（`quietTicks >= 2`，约 500ms 静默）或超时才退出（157）；退出前若没 `flushedForHandoff` 再 flush 一次并 `process.exit(0)`（161-162）。
- 硬限制：socket 不能跨进程交接，崩溃的 worker 会当场掐断正在流的响应（3-6 注释）。

## 5. 流上的隐私过滤 `createStreamFilter`（redact-cache.js:405）

**为什么必须跨 chunk**
- 敏感串（`sk-`、`Bearer`、JWT、邮箱、长数字）会被 SSE 的 delta 切在任意位置；逐块跑正则会漏掉跨块的那一段。所以缓冲、只释放"后续碎片不可能再拼成敏感串"的前缀（348-352 注释）。
- `HOLD = 16`（355，覆盖最长前缀 `github_pat_` 11 + 余量）；`MAX_STREAM_HOLD = 16384`（356）。

**释放边界怎么算**（`streamFlushLen`，371-402）
- 起点 `k = n - HOLD`（376），最多 3 轮修正（378）。
- token 串：`k` 前后都是 token 字符 → 边界推到该 token 串末尾（379-383）。`isTok` = 数字/字母/`- . _ ~ + @ %`（183-186）。
- 数字组：`digitGroupEnd`（358-369）——若边界左侧是数字、或右侧是数字，则向两侧吃掉由**数字/空格/连字符**组成的整段，段内数字 **≥ 11** 才把边界推到组末尾（366 `return digits >= 11 ? b : k`），否则不动。即手机号/身份证/卡号（带空格或连字符）永不半截释放；普通短数字照常释放。
- 边界溢出（`k >= n`）：`n <= MAX_STREAM_HOLD` 就整块 hold 返回 0（386-387），否则退到 `n - MAX_STREAM_HOLD`（387）。
- 前缀侦察：对 `PREFIX_HINTS` 逐个 `lastIndexOf(..., n-1)`，命中位置 `< k` 且距末尾 `<= MAX_STREAM_HOLD` 就把 `k` 拉回到前缀起点（392-396）——"看见 `sk-` 但 token 还没写完"时整段扣住。
- 兜底 `n - k > MAX_STREAM_HOLD` 再夹一次（397）；代理对不许劈开：高代理结尾则 `k + 1`（399-402）。
- `push` 只对释放出来的前缀跑 `redactSmart`，其余留在 `buf`（409-415）；`flush` 把剩余全部过滤后清空（416-420）。

**数字/长串截断的另一半**（`repl`，118-125）
- 命中长度 ≥16 且全为数字/空格/连字符时才走额外判定：身份证形状（`ID_SHAPE`，106）直接打码；卡号必须过 Luhn（107-116）才打码，不过就原样返回。其余规则命中一律 `***`。
- 这条不对称是**故意的**：`[范围外] test/redact_test.js:26` 断言 `order 1234567890123456 done` 不得被误伤。
- 过滤缓存：`cleanCache` 上限 100 000、`dirtyCache` 上限 2000，脏块结果只缓存 ≤32KB 的（164-166、169-174）；逐出按插入序、多删 25%，不是 LRU。

## 6. 重写时不能照抄的坑

1. **`raw` 不是原始字节**（sse.js:182）。行尾统一成 LF、注释与 BOM 丢失。pipe.js:11-13 的文件头注释与 55/72/84 的"byte-for-byte 直通"名不副实。Rust 若要求真无损，必须保留原始切片，而不是重建。
2. **注释会被提前写出**。`onComment` 在行级立即写（pipe.js:89），而 data 行只在 `_dispatch` 时才写 → 夹在字段行之间、位于空行之前的注释会**排到本事件之前**，顺序被破坏。
3. **backpressure 只报告最后一次写**（pipe.js:43-44）。一次 `push` 内多次 `write` 时，中间的 `false` 被后一次的 `true` 覆盖、或反之；`write()` 也从不看 `lastWriteOk` 就继续写。Rust 端应累积"本次 flush 是否发生过 WouldBlock"，而不是取最后一次。
4. **行流分支的 `droppingLine` 只认 `\n`**（pipe.js:126-132），而 SSEParser 的 `dropping` 同时认 `\r`（sse.js:82-86）。裸 CR 结尾的超长行会让 `droppingLine` 永不清零 → 该流此后**一直丢数据**。
5. **有替换规则就必重新序列化**（pipe.js:82、99-103）：`dirty` 只要 `rpInc.length` 就为真，未命中任何规则的 body 也被 `JSON.stringify` 洗掉原始空白与数字格式。
6. **两套解码层**（record.js:180 vs pipe.js:21）。移植时必须收敛成一层；同时 `MAX_SSE_LINE` 按 UTF-16 单元计数，Rust 只能选字节或字符，**不能**让它随分片方式变化（sse.js:141-150 就是在补这个洞）。[仓库现状] `rust/crates/agw-core/src/sse.rs` 头注释已声明改为"按字节切行、整行再解码"，上限也改成字节——这是比 JS 更干净的解法，本文件的其余结论与该选择不冲突。
7. **`[DONE]` 是无条件补的**（pipe.js:163）：`appendDone || sawDone`，而 `appendDone` 在调用侧只由 `clientFormat === 'openai'` 决定（record.js:233）、在 pipe 侧默认 `true`（pipe.js:23）。别的方言一旦漏传参或标签写错就会多出一帧。
8. **`_inflight` 注释与代码不一致**（record.js:463-465）：注释说 10 分钟，代码是 120000ms（2 分钟）。照抄会得到一个正在长跑却从面板消失的请求。
9. **`writeEventObj` 不更新 `lastEventName/lastEventId`**（pipe.js:47-51 只读不写）：重写帧之后的帧可能沿用更旧的名字。Rust 端要明确"谁负责推进这个游标"。
10. **流式过滤有 16KB 泄压阀**（redact-cache.js:386-397）：前缀距末尾超过 `MAX_STREAM_HOLD` 就停止扣留 → 超长 secret 可能未打码直接流出；同时每个 filter 实例会压住最多 16KB，多 tool index 时是 per-index 的内存（redact.js:118-119，`toolFs` 到 `end` 才清）。
11. **记录里没有 cached/reasoning**（record.js:508）：`usageCapture` 有、记录不写，只进 stats。重写若"补齐"字段，得同步改统计口径。
12. **热重启会在 500ms 静默后退出**（hot.js:153-162）：`finish` 事件到记录 `setImmediate` 落盘之间没有栅栏；用 `record.server` 异步上报时，那批记录有概率随进程退出而丢。
13. **两处轮转语义不同**：日志文件是"先写后转"（logfile.js:126），请求记录是"先查大小再追加"（record.js:54-63）。别混成一个函数。
