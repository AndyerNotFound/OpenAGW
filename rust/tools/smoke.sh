#!/usr/bin/env bash
# End-to-end smoke test: a real gateway process in front of a fake OpenAI upstream.
#
# Unit and conformance tests prove the converters; this proves the chain around them —
# config load, auth, routing, upstream call, conversion, streaming and the closed paths.
set -euo pipefail

BIN=${BIN:-target/debug/agw}
GW_PORT=${GW_PORT:-18080}
UP_PORT=${UP_PORT:-18081}
HERE=$(cd "$(dirname "$0")" && pwd)
TMP=$(mktemp -d)
UP_PID=""
GW_PID=""

cleanup() {
  [ -n "$GW_PID" ] && kill "$GW_PID" 2>/dev/null || true
  [ -n "$UP_PID" ] && kill "$UP_PID" 2>/dev/null || true
  rm -rf "$TMP"
}
trap cleanup EXIT

if [ ! -x "$BIN" ]; then
  echo "smoke: $BIN missing — run 'cargo build' first" >&2
  exit 1
fi

python3 "$HERE/fake-upstream.py" "$UP_PORT" &
UP_PID=$!

cat >"$TMP/config.json" <<JSON
{
  "listen": { "host": "127.0.0.1", "port": $GW_PORT },
  "cors": true,
  "apiKeys": [{ "key": "sk-test", "name": "smoke" }],
  "channels": [
    {
      "name": "fake",
      "type": "openai",
      "baseUrl": "http://127.0.0.1:$UP_PORT",
      "apiKey": "up-key",
      "useResponses": false,
      "models": ["fake-chat"],
      "default": true
    }
  ]
}
JSON

"$BIN" run --config "$TMP/config.json" >"$TMP/gateway.log" 2>&1 &
GW_PID=$!

ready=0
for _ in $(seq 1 100); do
  if curl -s -o /dev/null "http://127.0.0.1:$GW_PORT/v1/models" 2>/dev/null; then
    ready=1
    break
  fi
  sleep 0.1
done
if [ "$ready" != "1" ]; then
  echo "smoke: gateway did not start" >&2
  cat "$TMP/gateway.log" >&2
  exit 1
fi

fail() {
  echo "smoke: FAIL — $1" >&2
  echo "--- gateway log ---" >&2
  cat "$TMP/gateway.log" >&2
  exit 1
}

code() { curl -s -o /dev/null -w '%{http_code}' "$@"; }

[ "$(code "http://127.0.0.1:$GW_PORT/health")" = "404" ] || fail "/health must stay 404"
[ "$(code "http://127.0.0.1:$GW_PORT/v1/models")" = "401" ] || fail "models without a key must be 401"

MODELS=$(curl -s "http://127.0.0.1:$GW_PORT/v1/models" -H "authorization: Bearer sk-test")
echo "$MODELS" | grep -q '"fake-chat"' || fail "model list does not contain fake-chat"

CHAT=$(curl -s "http://127.0.0.1:$GW_PORT/v1/chat/completions" \
  -H "authorization: Bearer sk-test" -H "content-type: application/json" \
  -d '{"model":"fake-chat","messages":[{"role":"user","content":"hi"}]}')
echo "$CHAT" | grep -q '"Hello from fake"' || fail "non-streaming text missing: $CHAT"
echo "$CHAT" | grep -q '"reasoning_content":"because"' || fail "reasoning not carried: $CHAT"
echo "$CHAT" | grep -q '"name":"lookup"' || fail "tool call not carried: $CHAT"
echo "$CHAT" | grep -q '"cached_tokens":1' || fail "cached tokens not carried: $CHAT"

STREAM=$(curl -s -N "http://127.0.0.1:$GW_PORT/v1/chat/completions" \
  -H "authorization: Bearer sk-test" -H "content-type: application/json" \
  -d '{"model":"fake-chat","stream":true,"messages":[{"role":"user","content":"hi"}]}')
echo "$STREAM" | grep -q 'data: \[DONE\]' || fail "stream never terminated: $STREAM"
echo "$STREAM" | grep -q '"content":"Hel"' || fail "stream content missing: $STREAM"

# A Claude client talking to an OpenAI upstream: the response must be Claude-shaped.
CLAUDE=$(curl -s "http://127.0.0.1:$GW_PORT/v1/messages" \
  -H "x-api-key: sk-test" -H "anthropic-version: 2023-06-01" -H "content-type: application/json" \
  -d '{"model":"fake-chat","max_tokens":64,"messages":[{"role":"user","content":"hi"}]}')
echo "$CLAUDE" | grep -q '"type":"message"' || fail "claude envelope missing: $CLAUDE"
echo "$CLAUDE" | grep -q '"type":"tool_use"' || fail "claude tool_use missing: $CLAUDE"

# A Gemini client, same upstream.
GEMINI=$(curl -s "http://127.0.0.1:$GW_PORT/v1beta/models/fake-chat:generateContent" \
  -H "x-goog-api-key: sk-test" -H "content-type: application/json" \
  -d '{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}')
echo "$GEMINI" | grep -q '"candidates"' || fail "gemini envelope missing: $GEMINI"
echo "$GEMINI" | grep -q '"functionCall"' || fail "gemini functionCall missing: $GEMINI"

# A Responses client, same upstream.
RESP=$(curl -s "http://127.0.0.1:$GW_PORT/v1/responses" \
  -H "authorization: Bearer sk-test" -H "content-type: application/json" \
  -d '{"model":"fake-chat","input":"hi"}')
echo "$RESP" | grep -q '"object":"response"' || fail "responses envelope missing: $RESP"

echo "smoke: ok (models, chat, chat-stream, claude, gemini, responses, 401, 404)"
