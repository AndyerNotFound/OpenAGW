# Architecture

Five crates, one direction of dependency:

```text
agw-cli  ──▶ agw-gateway ──▶ agw-net ──▶ agw-config ──▶ agw-core
             (HTTP, routing)  (client)    (config.json)   (IR, dialects, SSE)
```

Nothing flows backwards. `agw-core` has no I/O and no async: it is a set of pure functions over
JSON values and bytes, which is what makes it testable against fixtures produced by the Node
implementation. `agw-net` is the only crate that opens sockets towards upstreams; `agw-gateway`
is the only crate that accepts them.

## Why the IR is `serde_json::Value`-shaped in places

The Node hub distinguishes `undefined` (key absent) from `null` (key present, value null), and a
client that sends `"temperature": null` expects that null to reach a same-dialect upstream. A
struct of `Option<f64>` cannot express that, so the request carries `Option<Value>` for those
fields and an `extra` map for everything the parser did not interpret. The pass-through rule is:
**a field this gateway has never heard of still reaches a same-dialect upstream untouched**.

## Request lifecycle (single instance)

```text
TCP ─▶ hyper http1
        │
        ├─ complete_path        /chat/completions → /v1/chat/completions (only if it lands on a known endpoint)
        ├─ public whitelist     /v1*, /v1beta*, /user*, /plugins*, /api/app*  — else 404 (/health stays 404)
        ├─ dispatch             chat | messages | responses | gemini | passthrough | models
        ├─ auth                 Bearer | x-api-key | x-goog-api-key | ?key=  → 401/403/429
        ├─ pick_channels        lock/breaker filter → forced → modelMap → models → default → rotate → sticky
        └─ per candidate
             build              same_wire? verbatim + model rewrite : canonical → target dialect
             send               reqwest (per-channel proxy/TLS, no redirects, no decompression)
             classify           conn-error | retryable-status | passthrough | success
             retry              400ms·n same channel (conn) / Retry-After or 400·2ⁿ (status) → next candidate
             respond            direct? bytes verbatim : parse upstream → canonical → client dialect
```

Streaming replaces the last step with: upstream SSE → `SseParser` → `SSEDecoder` payloads →
`StreamParser` (dialect-specific) → canonical events → `ClientWriter` (dialect-specific) →
the socket. Every writer emits its own terminator (`[DONE]`, `message_stop`,
`response.completed`) exactly once.

## Invariants worth keeping

1. **Order is the security model.** Completion runs after instance routing and before the
   whitelist, so it can never re-open a closed prefix. Moving it either way re-opens `/health`.
2. **A same-wire request is never rebuilt.** Rebuilding it would drop `cache_control`
   breakpoints, thinking history and provider-specific parameters.
3. **Failover never rewrites a response it already started.** Once bytes are on the wire the
   only honest thing left is to close the stream.
4. **Error bodies belong to the client's dialect,** not to the upstream's.
5. **The CLI refuses to silently downgrade.** `tls.enable` without a TLS listener is an error,
   not a warning; the Node single-instance path falls back to plaintext, and that is the one
   behaviour not worth copying.

## Test strategy

| Layer | How it is checked |
|---|---|
| converters, SSE, writers | `agw-core/tests/conformance.rs` replays inputs through the Rust port and through `convert.js` (`tools/gen-fixtures.js`), and demands identical output; ids and `created` stamps normalised |
| config normalisation | unit tests per rule (`keyLength` clamps, invalid channels dropped, proxy strings parsed) |
| routing | unit tests for candidate collection, rotation, locking, default fallback |
| auth | unit tests for the four token carriers, quota → 429, expiry parsing |
| the chain | `tools/smoke.sh` starts a real gateway against a fake upstream and checks models / chat / chat-stream / claude / gemini / responses / 401 / 404 |

The fixtures are committed. When the Node oracle changes, `node rust/tools/gen-fixtures.js`
regenerates them and the Rust tests fail until the port follows — that is the point.
