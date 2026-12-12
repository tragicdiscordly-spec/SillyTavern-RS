// Run from the project root. Both the upstream and the test server use loopback.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { mkdtemp, readdir, rm } from 'node:fs/promises';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';

const bin = resolve(process.argv[2] ?? 'target/release/sillytavern-rs' + (process.platform === 'win32' ? '.exe' : ''));
const testDir = await mkdtemp(join(tmpdir(), 'sillytavern-responses-'));
const requests = [];
const call = { type: 'function_call', call_id: 'call_1', name: 'lookup', arguments: '{}' };
const message = { type: 'message', content: [{ type: 'output_text', text: 'Hi 👋' }] };
const snapshot = {
    status: 'completed',
    output: [{ type: 'reasoning', summary: [{ text: 'Summary' }] }, message, call],
    usage: { input_tokens: 9, output_tokens: 3, total_tokens: 12 },
};

const mock = createServer(async (req, res) => {
    let raw = '';
    req.setEncoding('utf8');
    for await (const part of req) raw += part;
    const body = raw ? JSON.parse(raw) : {};
    requests.push({ path: req.url, body, headers: req.headers });
    const json = (obj, code = 200) => res.writeHead(code, { 'Content-Type': 'application/json' }).end(JSON.stringify(obj));
    if (req.method === 'GET') return json({ data: [{ id: 'mock-model' }] });
    if (req.url === '/v1/chat/completions') return json({ choices: [{ message: { content: 'legacy' } }] });
    if (body.model === 'rate-limit') return json({ error: { type: 'insufficient_quota', message: 'Test limit' } }, 429);
    if (!body.stream || body.model === 'snapshot') return json(snapshot);
    res.writeHead(200, { 'Content-Type': 'text/event-stream' });
    const event = data => 'event: ' + data.type + '\r\ndata: ' + JSON.stringify(data) + '\r\n\r\n';
    if (body.model === 'broken') return res.end('data: {');
    if (body.model === 'failed') return res.end(event({ type: 'response.failed', response: { error: { message: 'Failed' } } }));
    const payload = Buffer.from(': heartbeat\r\n\r\n' + [
        { type: 'response.reasoning_summary_text.delta', delta: 'Summary' },
        { type: 'response.output_text.delta', delta: 'Hi ' },
        { type: 'response.output_text.delta', delta: '👋' },
        { type: 'response.output_item.done', output_index: 2, item: call },
        { type: 'response.completed', response: snapshot },
    ].map(event).join(''));
    const cut = payload.indexOf('👋') + 1;
    res.write(payload.subarray(0, cut));
    await delay(15);
    res.end(payload.subarray(cut));
});

async function listen(server) {
    server.listen(0, '127.0.0.1');
    await once(server, 'listening');
    return server.address().port;
}

const upstream = 'http://127.0.0.1:' + await listen(mock) + '/v1';
const probe = createServer();
const port = await listen(probe);
await new Promise(resolve => probe.close(resolve));
const url = 'http://127.0.0.1:' + port;
const server = spawn(bin, [
    '--serverDir', process.cwd(), '--configPath', join(testDir, 'config.yaml'), '--dataRoot', join(testDir, 'data'),
    '--listen', 'false', '--port', String(port), '--enableIPv6', 'false', '--browserLaunchEnabled', 'false',
], {
    cwd: testDir, windowsHide: true, stdio: ['ignore', 'ignore', 'inherit'],
    env: { ...process.env, FORCE_GLOBAL_MODE: 'false', NO_PROXY: '127.0.0.1,localhost' },
});
const exited = once(server, 'exit');
try {
    let csrf;
    for (let i = 0; i < 200 && server.exitCode === null; i++) {
        csrf = await fetch(url + '/csrf-token').catch(() => null);
        if (csrf) break;
        await delay(100);
    }
    assert.ok(csrf?.ok, 'Test server failed to start');
    const headers = {
        cookie: csrf.headers.getSetCookie().map(c => c.split(';')[0]).join('; '),
        'x-csrf-token': (await csrf.json()).token,
        'content-type': 'application/json',
    };
    const post = (path, body, extra = {}) => fetch(url + path, {
        method: 'POST', headers: { ...headers, ...extra }, body: JSON.stringify(body), signal: AbortSignal.timeout(10000),
    });
    const settings = await (await post('/api/settings/get', {})).json();
    assert.equal(settings.enable_extensions_auto_update, false);
    assert.deepEqual(settings.world_names, []);
    assert.deepEqual(await (await post('/api/characters/all', {})).json(), []);
    const profile = JSON.parse(settings.settings);
    assert.deepEqual(profile.tag_map, {});
    assert.deepEqual(profile.power_user.personas, {});
    assert.equal(profile.oai_settings.proxy_password, '');
    for (const dir of ['characters', 'chats', 'group chats', 'groups', 'worlds']) {
        assert.deepEqual(await readdir(join(testDir, 'data', 'default-user', dir)), [], dir);
    }
    const lib = await fetch(url + '/lib.js');
    assert.ok(lib.ok && (await lib.text()).includes('initLibraryShims'), 'Build the UI with npm --prefix tools/ui run build');
    const api = '/api/backends/chat-completions/';
    const common = {
        chat_completion_source: 'custom', custom_url: upstream, model: 'mock-model',
        messages: [{ role: 'user', content: 'Hello' }], max_tokens: 120, use_responses_api: true,
    };
    const generate = (opts, headers) => post(api + 'generate', { ...common, ...opts }, headers);
    const status = await post(api + 'status', { chat_completion_source: 'custom', custom_url: upstream + '/responses/' });
    assert.equal((await status.json()).data[0].id, 'mock-model');
    assert.equal(requests.at(-1).path, '/v1/models');
    const legacy = await generate({ use_responses_api: false });
    assert.equal((await legacy.json()).choices[0].message.content, 'legacy');
    assert.equal(requests.at(-1).path, '/v1/chat/completions');
    assert.deepEqual(requests.at(-1).body.messages, common.messages);

    const response = await generate({
        custom_url: upstream + '/responses/?test=1', use_responses_api: false,
        custom_include_headers: 'X-Test: demo', custom_include_body: 'metadata: {suite: test}', custom_exclude_body: '- temperature',
        messages: [
            { role: 'system', name: 'example_user', content: 'Example' },
            { role: 'user', content: [{ type: 'text', text: 'Look' }, { type: 'image_url', image_url: { url: 'https://example.invalid/a.png' } }] },
            { role: 'assistant', content: null, tool_calls: [{ id: 'call_0', type: 'function', function: { name: 'lookup', arguments: '{}' } }] },
            { role: 'tool', tool_call_id: 'call_0', content: 'result' },
        ],
        user_name: 'Guest', temperature: 0.7, n: 3, stop: ['stop'], frequency_penalty: 1, seed: 1,
        tools: [{ type: 'function', function: { name: 'lookup', parameters: { type: 'object' } } }],
        tool_choice: { type: 'function', function: { name: 'lookup' } },
        json_schema: { name: 'test', value: { type: 'object', properties: {} } },
    });
    assert.equal(response.status, 200);
    const { path, headers: sentHeaders, body } = requests.at(-1);
    assert.equal(path, '/v1/responses?test=1');
    assert.equal(sentHeaders['x-test'], 'demo');
    assert.equal(body.metadata.suite, 'test');
    assert.equal(body.store, false);
    assert.equal(body.max_output_tokens, 120);
    for (const key of ['temperature', 'messages', 'n', 'stop', 'frequency_penalty', 'seed', 'max_tokens']) assert.ok(!(key in body));
    assert.deepEqual(body.input[0], { role: 'system', content: 'Guest: Example' });
    assert.equal(body.input[1].content[1].type, 'input_image');
    assert.equal(body.input[2].type, 'function_call');
    assert.deepEqual(body.input[3], { type: 'function_call_output', call_id: 'call_0', output: 'result' });
    assert.equal(body.tools[0].name, 'lookup');
    assert.deepEqual(body.tool_choice, { type: 'function', name: 'lookup' });
    assert.equal(body.text.format.name, 'test');
    const result = await response.json();
    assert.equal(result.choices[0].message.content, 'Hi 👋');
    assert.equal(result.choices[0].message.reasoning_content, 'Summary');
    assert.equal(result.choices[0].message.tool_calls[0].id, 'call_1');
    assert.equal(result.usage.prompt_tokens, 9);

    async function stream(options, extra) {
        const reply = await generate({ ...options, stream: true }, extra);
        assert.match(reply.headers.get('content-type'), /text\/event-stream/);
        const chunks = (await reply.text()).trim().split('\n\n');
        assert.equal(chunks.pop(), 'data: [DONE]');
        return chunks.map(x => JSON.parse(x.slice(6)));
    }
    const events = await stream({
        chat_completion_source: 'openai', reverse_proxy: upstream + '/', model: 'gpt-5',
        max_completion_tokens: 222, include_reasoning: true, reasoning_effort: 'low',
    }, { 'x-resumable-id': 'local-smoke-test-01' });
    const sent = requests.at(-1);
    assert.equal(sent.path, '/v1/responses');
    assert.deepEqual(sent.body.reasoning, { summary: 'auto', effort: 'low' });
    assert.equal(sent.body.max_output_tokens, 222);
    assert.equal(events.map(x => x.choices[0].delta.content).join(''), 'Hi 👋');
    assert.equal(events.map(x => x.choices[0].delta.reasoning_content).join(''), 'Summary');
    const calls = events.flatMap(x => x.choices[0].delta.tool_calls ?? []);
    assert.equal(calls.length, 1);
    assert.equal(calls[0].index, 0);
    assert.equal(events.at(-1).choices[0].finish_reason, 'tool_calls');
    assert.equal((await stream({ model: 'snapshot' }))[0].choices[0].delta.content, 'Hi 👋');
    assert.equal((await stream({ model: 'failed' }))[0].error.message, 'Failed');
    assert.ok((await stream({ model: 'broken' }))[0].error.message);
    const limit = await generate({ model: 'rate-limit' });
    assert.equal(limit.status, 429);
    assert.equal((await limit.json()).quota_error, true);
    console.log('Passed isolated Responses, streaming, errors, model discovery, settings, UI bundle and legacy chat checks.');
} finally {
    if (server.exitCode === null) server.kill();
    await exited;
    mock.close();
    mock.closeAllConnections();
    await rm(testDir, { recursive: true, force: true, maxRetries: 3 });
}
