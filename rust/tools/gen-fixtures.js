#!/usr/bin/env node
'use strict';
/*
 * Conformance fixture generator.
 *
 * The Node implementation stays the oracle until the Rust port has replaced it, so every
 * expectation in `rust/fixtures/conformance.json` is produced by running the real
 * `convert.js` / `sse.js` on a fixed input. The Rust test suite replays the same inputs and
 * must reproduce the same output — that is what makes this a port instead of a rewrite that
 * merely looks similar.
 *
 * Run:  node rust/tools/gen-fixtures.js   (writes rust/fixtures/conformance.json)
 */

const path = require('path');
const fs = require('fs');
const convert = require(path.join(__dirname, '..', '..', 'convert.js'));

// ---------------------------------------------------------------- normalisation

// Ids are random by design; timestamps are "now". Everything else must match exactly.
const ID_RE = /(chatcmpl-|msg_|resp_|rs_|fc_|toolu_|call_)[0-9a-f]{10,}/g;

function normString(s) {
  return String(s)
    .replace(ID_RE, '$1<id>')
    .replace(/("created(?:_at)?":)\d+/g, (m, p) => p + '0');
}

function normValue(v) {
  if (typeof v === 'string') return normString(v);
  if (Array.isArray(v)) return v.map(normValue);
  if (v && typeof v === 'object') {
    const out = {};
    for (const k of Object.keys(v)) {
      if ((k === 'created' || k === 'created_at') && typeof v[k] === 'number') out[k] = 0;
      else out[k] = normValue(v[k]);
    }
    return out;
  }
  return v;
}

// ---------------------------------------------------------------- helper

function mockRes() {
  const state = { body: '' };
  return {
    write(chunk) {
      state.body += chunk;
      return true;
    },
    end() {},
    get body() {
      return state.body;
    },
  };
}

const PARSERS = {
  openai: convert.openaiToCanonical,
  claude: convert.claudeToCanonical,
  gemini: convert.geminiToCanonical,
  responses: convert.responsesToCanonical,
};

const BUILDERS = {
  openai: (c, opts) => convert.canonicalToOpenAIBody(c, opts),
  claude: (c) => convert.canonicalToClaudeBody(c),
  gemini: (c) => convert.canonicalToGeminiBody(c),
  responses: (c) => convert.canonicalToResponsesBody(c),
};

const RESP_PARSERS = {
  openai: convert.openaiRespToCanonical,
  claude: convert.claudeRespToCanonical,
  gemini: convert.geminiRespToCanonical,
  responses: convert.responsesRespToCanonical,
};

const RESP_BUILDERS = {
  openai: convert.canonicalToOpenAIResp,
  claude: convert.canonicalToClaudeResp,
  gemini: convert.canonicalToGeminiResp,
  responses: convert.canonicalToResponsesResp,
};

const ALL = ['openai', 'claude', 'gemini', 'responses'];

// ---------------------------------------------------------------- request inputs

const REQUEST_CASES = [
  {
    name: 'openai-full',
    dialect: 'openai',
    urlModel: 'url-model',
    body: {
      model: 'deepseek-chat',
      stream: true,
      messages: [
        { role: 'system', content: 'you are terse' },
        {
          role: 'user',
          content: [
            { type: 'text', text: 'describe' },
            { type: 'image_url', image_url: { url: 'https://example.test/a.png' } },
          ],
        },
        {
          role: 'assistant',
          content: '',
          tool_calls: [
            { id: 'call_fixed_1', type: 'function', function: { name: 'lookup', arguments: '{"q":"x"}' } },
          ],
        },
        { role: 'tool', tool_call_id: 'call_fixed_1', content: '{"found":true}' },
        { role: 'developer', content: 'internal note' },
        { role: 'function', name: 'legacy_fn', content: 'legacy result' },
      ],
      temperature: 0.7,
      top_p: 0.9,
      max_completion_tokens: 256,
      stop: 'END',
      tools: [{ type: 'function', function: { name: 'lookup', parameters: { type: 'object' } } }],
      tool_choice: { type: 'function', function: { name: 'lookup' } },
      seed: 7,
      foo: 'bar',
      _internal: 'dropped',
      reasoning: { effort: 'high' },
    },
  },
  {
    name: 'openai-text-parts',
    dialect: 'openai',
    body: {
      model: 'gpt-4o',
      messages: [
        { role: 'user', content: [{ type: 'text', text: 'a' }, { type: 'text', text: 'b' }] },
        { role: 'assistant', content: [{ type: 'text', text: 'c' }] },
      ],
      max_tokens: 16,
      stream: false,
    },
  },
  {
    name: 'claude-full',
    dialect: 'claude',
    urlModel: 'claude-url-model',
    body: {
      model: 'claude-sonnet',
      stream: true,
      system: [{ type: 'text', text: 'line 1' }, { type: 'text', text: 'line 2' }],
      messages: [
        {
          role: 'user',
          content: [
            { type: 'text', text: 'look' },
            { type: 'image', source: { type: 'base64', media_type: 'image/png', data: 'AAAA' } },
            { type: 'image', source: { type: 'url', url: 'https://example.test/b.png' } },
            { type: 'thinking', thinking: 'dropped' },
          ],
        },
        {
          role: 'assistant',
          content: [
            { type: 'text', text: 'checking' },
            { type: 'tool_use', id: 'toolu_fixed_1', name: 'search', input: { q: 'x' } },
          ],
        },
        {
          role: 'user',
          content: [{ type: 'tool_result', tool_use_id: 'toolu_fixed_1', content: [{ type: 'text', text: 'ok' }] }],
        },
      ],
      temperature: 0.2,
      top_p: 0.8,
      top_k: 5,
      max_tokens: 1024,
      stop_sequences: ['STOP'],
      tools: [{ name: 'search', description: 'web', input_schema: { type: 'object' } }],
      tool_choice: { type: 'any' },
      metadata: { user_id: 'user-42' },
      unknown_field: { nested: true },
    },
  },
  {
    name: 'gemini-full',
    dialect: 'gemini',
    urlModel: 'gemini-2.5-pro',
    body: {
      model: 'ignored-by-url',
      contents: [
        {
          role: 'user',
          parts: [
            { text: 'hello' },
            { inlineData: { mimeType: 'image/jpeg', data: 'BBBB' } },
            { fileData: { fileUri: 'https://example.test/c.jpg' } },
            { text: 'hidden thought', thought: true },
          ],
        },
        {
          role: 'model',
          parts: [{ text: 'calling' }, { functionCall: { name: 'find', args: { q: 'y' } } }],
        },
        {
          role: 'user',
          parts: [{ functionResponse: { name: 'find', response: { hits: 1 } } }],
        },
      ],
      systemInstruction: { parts: [{ text: 'be brief' }] },
      generationConfig: {
        temperature: 0.4,
        topP: 0.95,
        topK: 3,
        maxOutputTokens: 300,
        stopSequences: ['X'],
        responseMimeType: 'application/json',
        responseSchema: { type: 'object', properties: { a: { type: 'string' } } },
        thinkingConfig: { thinkingBudget: 2048 },
        candidateCount: 1,
        seed: 11,
        customKnob: 5,
      },
      tools: [{ functionDeclarations: [{ name: 'find', description: 'search', parameters: { type: 'object' } }] }],
      toolConfig: { functionCallingConfig: { mode: 'ANY', allowedFunctionNames: ['find'] } },
      safetySettings: [{ category: 'HARM', threshold: 'BLOCK_NONE' }],
      stream: true,
    },
  },
  {
    name: 'responses-full',
    dialect: 'responses',
    body: {
      model: 'o3-mini',
      stream: true,
      instructions: [{ type: 'message', text: 'be exact' }, { type: 'text', text: ' and short' }],
      input: [
        { type: 'message', role: 'user', content: [{ type: 'input_text', text: 'question' }] },
        { type: 'function_call', call_id: 'call_fixed_9', name: 'calc', arguments: '{"x":2}' },
        { type: 'function_call_output', call_id: 'call_fixed_9', output: '{"y":4}' },
        'plain follow-up',
        { type: 'message', role: 'system', content: [{ type: 'input_text', text: 'extra system' }] },
      ],
      tools: [{ type: 'function', name: 'calc', description: 'math', parameters: { type: 'object' } }],
      tool_choice: { type: 'function', name: 'calc' },
      text: { format: { type: 'json_schema', name: 'out', schema: { type: 'object' }, strict: true } },
      reasoning: { effort: 'medium' },
      max_output_tokens: 512,
      temperature: 1,
      stop: ['DONE'],
      store: false,
    },
  },
  {
    name: 'openai-empty',
    dialect: 'openai',
    body: { model: 'm', messages: [] },
  },
];

// ---------------------------------------------------------------- response inputs

const RESPONSE_CASES = [
  {
    name: 'openai-response',
    dialect: 'openai',
    body: {
      id: 'chatcmpl-fixed',
      choices: [
        {
          index: 0,
          message: {
            role: 'assistant',
            content: 'hello there',
            reasoning_content: 'thinking',
            tool_calls: [{ id: 'call_fixed_2', type: 'function', function: { name: 'f', arguments: '{"a":1}' } }],
          },
          finish_reason: 'tool_calls',
        },
      ],
      usage: {
        prompt_tokens: 12,
        completion_tokens: 34,
        prompt_tokens_details: { cached_tokens: 5 },
        completion_tokens_details: { reasoning_tokens: 6 },
      },
    },
  },
  {
    name: 'claude-response',
    dialect: 'claude',
    body: {
      id: 'msg_fixed',
      type: 'message',
      role: 'assistant',
      content: [
        { type: 'thinking', thinking: 'hmm' },
        { type: 'text', text: 'partial' },
        { type: 'tool_use', id: 'toolu_fixed_2', name: 'g', input: { b: 2 } },
      ],
      stop_reason: 'max_tokens',
      usage: { input_tokens: 20, output_tokens: 30, cache_read_input_tokens: 7, cache_creation_input_tokens: 3 },
    },
  },
  {
    name: 'gemini-response',
    dialect: 'gemini',
    body: {
      candidates: [
        {
          content: {
            role: 'model',
            parts: [{ text: 'thought', thought: true }, { text: 'answer' }, { functionCall: { name: 'h', args: { c: 3 } } }],
          },
          finishReason: 'SAFETY',
        },
      ],
      usageMetadata: {
        promptTokenCount: 8,
        candidatesTokenCount: 9,
        cachedContentTokenCount: 2,
        thoughtsTokenCount: 4,
      },
    },
  },
  {
    name: 'responses-response',
    dialect: 'responses',
    body: {
      id: 'resp_fixed',
      status: 'incomplete',
      output: [
        { type: 'reasoning', summary: [{ type: 'summary_text', text: 'why' }] },
        { type: 'function_call', id: 'fc_fixed', call_id: 'call_fixed_3', name: 'k', arguments: '{"d":4}' },
        { type: 'message', content: [{ type: 'output_text', text: 'done' }] },
      ],
      usage: {
        input_tokens: 5,
        output_tokens: 6,
        input_tokens_details: { cached_tokens: 1 },
        output_tokens_details: { reasoning_tokens: 2 },
      },
    },
  },
];

// ---------------------------------------------------------------- stream inputs

const STREAM_CASES = [
  {
    name: 'openai-stream',
    dialect: 'openai',
    frames: [
      { choices: [{ delta: { role: 'assistant', content: '' } }] },
      { choices: [{ delta: { content: 'Hel' } }] },
      { choices: [{ delta: { content: 'lo' } }] },
      { choices: [{ delta: { reasoning_content: 'think' } }] },
      { choices: [{ delta: { tool_calls: [{ index: 0, id: 'call_fixed_4', function: { name: 'f', arguments: '' } }] } }] },
      { choices: [{ delta: { tool_calls: [{ index: 0, function: { arguments: '{"a":' } }] } }] },
      { choices: [{ delta: { tool_calls: [{ index: 0, function: { arguments: '1}' } }] } }] },
      { choices: [{ delta: {}, finish_reason: 'tool_calls' }], usage: { prompt_tokens: 4, completion_tokens: 5 } },
    ],
  },
  {
    name: 'claude-stream',
    dialect: 'claude',
    frames: [
      { type: 'message_start', message: { usage: { input_tokens: 9, cache_read_input_tokens: 2 } } },
      { type: 'content_block_start', index: 0, content_block: { type: 'text', text: '' } },
      { type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text: 'Hi' } },
      { type: 'content_block_stop', index: 0 },
      { type: 'content_block_start', index: 1, content_block: { type: 'tool_use', id: 'toolu_fixed_3', name: 'g', input: {} } },
      { type: 'content_block_delta', index: 1, delta: { type: 'input_json_delta', partial_json: '{"b":' } },
      { type: 'content_block_delta', index: 1, delta: { type: 'input_json_delta', partial_json: '2}' } },
      { type: 'content_block_stop', index: 1 },
      { type: 'message_delta', delta: { stop_reason: 'tool_use' }, usage: { output_tokens: 12 } },
      { type: 'message_stop' },
    ],
  },
  {
    name: 'gemini-stream',
    dialect: 'gemini',
    frames: [
      { candidates: [{ content: { role: 'model', parts: [{ text: 'th', thought: true }] } }] },
      { candidates: [{ content: { role: 'model', parts: [{ text: 'answer' }] } }] },
      { candidates: [{ content: { role: 'model', parts: [{ functionCall: { name: 'h', args: { c: 3 } } }] } }] },
      { candidates: [{ content: { role: 'model', parts: [] }, finishReason: 'MAX_TOKENS' }], usageMetadata: { promptTokenCount: 3, candidatesTokenCount: 4, thoughtsTokenCount: 1 } },
    ],
  },
  {
    name: 'responses-stream',
    dialect: 'responses',
    frames: [
      { type: 'response.created', response: { status: 'in_progress' } },
      { type: 'response.output_item.added', item: { type: 'function_call', id: 'fc_fixed2', call_id: 'call_fixed_5', name: 'k' } },
      { type: 'response.function_call_arguments.delta', delta: '{"d":' },
      { type: 'response.function_call_arguments.delta', delta: '4}' },
      { type: 'response.output_text.delta', delta: 'text' },
      { type: 'response.completed', response: { status: 'completed', usage: { input_tokens: 7, output_tokens: 8 } } },
    ],
  },
];

// ---------------------------------------------------------------- generation

function parseCase(c) {
  return normValue(PARSERS[c.dialect || 'openai'](c.body, c.urlModel));
}

function requestFixtures() {
  return REQUEST_CASES.map((c) => {
    const dialect = c.dialect || 'openai';
    const canonical = parseCase({ ...c, dialect });
    const builds = ALL.map((target) => ({
      dialect: target,
      body: normValue(BUILDERS[target](JSON.parse(JSON.stringify(canonical)))),
    }));
    return {
      name: c.name,
      dialect,
      urlModel: c.urlModel || null,
      body: c.body,
      canonical,
      builds,
    };
  });
}

function responseFixtures() {
  return RESPONSE_CASES.map((c) => {
    const canonical = normValue(RESP_PARSERS[c.dialect](c.body));
    const targets = ALL.map((target) => ({
      dialect: target,
      model: 'served-model',
      body: normValue(RESP_BUILDERS[target](JSON.parse(JSON.stringify(canonical)), 'served-model')),
    }));
    return { name: c.name, dialect: c.dialect, body: c.body, canonical, targets };
  });
}

function streamFixtures() {
  return STREAM_CASES.map((c) => {
    const targets = [];
    for (const client of ALL) {
      const res = mockRes();
      const writer = client === 'responses'
        ? convert.makeResponsesWriter(res, 'served-model')
        : convert.makeWriter(client, res, 'served-model', { geminiArray: false });
      // The Responses upstream has its own parser class; UpstreamStreamParser only knows
      // openai/claude/gemini and silently treats anything else as gemini.
      const parser = c.dialect === 'responses'
        ? new convert.ResponsesStreamParser((ev) => writer.onEvent(ev))
        : new convert.UpstreamStreamParser(c.dialect, (ev) => writer.onEvent(ev));
      for (const f of c.frames) parser.handle(f);
      parser.finish();
      targets.push({ dialect: client, geminiArray: false, sse: normString(res.body) });
    }
    // Gemini clients also accept a plain JSON array when alt=sse is absent.
    {
      const res = mockRes();
      const writer = convert.makeWriter('gemini', res, 'served-model', { geminiArray: true });
      const parser = c.dialect === 'responses'
        ? new convert.ResponsesStreamParser((ev) => writer.onEvent(ev))
        : new convert.UpstreamStreamParser(c.dialect, (ev) => writer.onEvent(ev));
      for (const f of c.frames) parser.handle(f);
      parser.finish();
      targets.push({ dialect: 'gemini', geminiArray: true, sse: normString(res.body) });
    }
    return { name: c.name, dialect: c.dialect, frames: c.frames, targets };
  });
}

const out = {
  generatedFrom: 'convert.js',
  note: 'Ids and created/created_at are normalised; every other byte must match.',
  requests: requestFixtures(),
  responses: responseFixtures(),
  streams: streamFixtures(),
};

const file = path.join(__dirname, '..', 'fixtures', 'conformance.json');
fs.mkdirSync(path.dirname(file), { recursive: true });
fs.writeFileSync(file, JSON.stringify(out, null, 2) + '\n');
console.log('fixtures written:', file);
console.log('requests=', out.requests.length, 'responses=', out.responses.length, 'streams=', out.streams.length);
