# Rust port — scope, mapping, and what is deliberately not here yet

This tree is a **port**, not a re-design: the Node implementation stays the reference and,
until it is retired, the oracle. `rust/tools/gen-fixtures.js` runs the real `convert.js` /
`sse.js` over a fixed input set and writes `rust/fixtures/conformance.json`; `agw-core`'s
conformance tests replay the same inputs and must produce the same output (ids and `created`
stamps normalised, everything else exact).

## Module map

| Node | Rust | Status |
|---|---|---|
| `convert.js` (requests) | `agw-core::dialect::{openai,claude,gemini,responses}::parse` | ported |
| `convert.js` (upstream bodies) | same modules, `build` | ported |
| `convert.js` (responses) | same modules, `parse_response` / `build_response` | ported |
| `convert.js` (`UpstreamStreamParser`, `ResponsesStreamParser`) | `agw-core::stream::StreamParser` | ported |
| `convert.js` (`makeWriter`, `makeResponsesWriter`) | `agw-core::writer::ClientWriter` | ported |
| `sse.js` (`SSEParser`, `SSEDecoder`) | `agw-core::sse` | ported |
| `util.js` (`toText`, `normStop`, `randId`, truthiness) | `agw-core::util` | ported |
| `config.js` (`applyDefaults`, `loadConfig`, `normalizeProxy`) | `agw-config` | ported (no config encryption) |
| `router.js` (`pickChannels`, `checkAuth`, `sendError`, models list) | `agw-gateway::{route,auth,errors,handlers}` | ported (single instance) |
| `record.js` (failover loop) | `agw-gateway::handlers::converse` | ported (see deviations) |
| `proxy.js` (dialing) | `agw-net` (reqwest) | ported via library |
| `upstream.js` (`joinUrl`) | `agw-gateway::upstream::join_url` | ported |
| `endpoints.js` (completion) | `agw-gateway::endpoints` | ported |
| `server.js` (routing order, whitelist) | `agw-gateway::handlers` | ported (single instance) |
| `pool.js` (multi-instance) | — | **not ported** |
| `admin.js` / `panel-auth.js` / `m3/` | — | **not ported** |
| `plugins.js` / `plugin-security.js` | — | **not ported** |
| `record.js` (records, stats) | — | **not ported** |
| `redact.js` / `redact-cache.js` | — | **not ported** |
| `ratelimit.js` | — | **not ported** |
| `crypt.js` | — | **not ported** |
| `mdns.js` | — | **not ported** |
| `logfile.js` | `agw-gateway::log` (stderr only) | partial |
| `agw.js` (CLI) | `agw-cli` (`run` / `gen-config` / `version`) | partial |

## Deviations that are intentional

1. **SSE line cap is bytes, not UTF-16 units.** `sse.js` counts `line.length`; this port counts
   bytes. At 8 MB the difference is invisible for real frames, and counting bytes is what the
   runaway-line guard is actually protecting (memory).
2. **`rand_id` is a counter, not a CSPRNG.** The ids are opaque (`chatcmpl-…`, `msg_…`, `call_…`),
   nothing routes on them, and pulling a random number generator into a pure crate was not worth
   it. Fixture tests normalise ids on both sides.
3. **Unknown message roles become `user`.** The Node code copies `m.role` verbatim, including
   nonsense values; the Rust IR has a `Role` enum. Valid clients are unaffected.
4. **`isConnErr` is widened.** The Node regex only matched libuv-style messages, so SOCKS5
   `CONNECT failed: connection refused` and `connect timeout (h:p)` never triggered a same-channel
   retry — they switched channels on the first failure. This port classifies on the error chain
   and keeps the old text patterns as a fallback.
5. **Proxy client cache keys include credentials and the connect timeout.** `proxy.js` keyed on
   `type:host:port:insecure`, so two channels sharing a proxy host silently shared the first
   channel's credentials.
6. **`connectTimeout` now covers the proxy handshake.** In Node it only covered the TCP hop to
   the proxy; `proxy.js` clears the timer in the connect callback, so SOCKS5/CONNECT handshakes
   had no timeout at all. `reqwest` applies it to the whole connect phase.
7. **No transparent decompression.** Same as Node: the request carries no `Accept-Encoding` and
   nothing is decoded, so a compressed `text/event-stream` looks equally broken in both builds
   instead of silently turning into garbage later.
8. **Streaming sink is an unbounded channel.** A slow client can therefore buffer unboundedly,
   which is a real risk the Node build also has (`pipe.js` only reports the last `write()`'s
   backpressure). Making the sink await is a `ClientSink` refactor, tracked below.

## Known gaps (loud, not silent)

The CLI warns at startup when a config asks for something this build cannot do:

- `tls.enable` → **refuses to start**. Serving plaintext while the config says TLS is a silent
  downgrade; the Node single-instance path falls back to HTTP on a certificate error, which is
  exactly the behaviour worth not copying.
- `redact.enable` → logs that the privacy filter is not ported. `direct = same_wire` is used
  regardless, because routing a body through the hub without filtering would only drop fields.
- `proxy` on a channel without the `socks` feature is impossible by construction (feature is on).

## Next rounds

1. TLS listener (rustls) with fail-closed certificate loading, then `tlsBlocked`.
2. Privacy filter (`redact.js` + `redact-cache.js`) including the streaming state machine.
3. Records + stats + `logfile.js` rotation; `redact` in the record writer.
4. Rate limiting (`ratelimit.js`) wired into the request path.
5. Multi-instance pool (`pool.js`), instance prefix stripping, `tlsOnly`.
6. Admin panel + plugin kernel + mDNS.
7. `paramOverride` (`override.js`) — currently parsed and preserved, but not applied.
8. Interactive CLI (`inst` / `chan` / `router` / `card` …).
