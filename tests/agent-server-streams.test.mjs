import assert from 'node:assert/strict';
import test from 'node:test';
import { invoke } from '../src/tauri-bridge.js';
import { createAgentToolsApi } from '../src/tauri/main/api/agent-tools.js';
import { createAgentRunLiveSubscribe } from '../src/tauri/main/api/agent-run-live-subscription.js';

const encoder = new TextEncoder();
const tick = () => new Promise(resolve => setImmediate(resolve));

function serverPage(t, rpc) {
    const page = new EventTarget();
    const originals = { window: globalThis.window, fetch: globalThis.fetch, identity: globalThis.__TAURITAVERN_HOST__ };
    const clients = new Set();
    page.location = new URL('https://tt.example/');
    page.clients = clients;
    globalThis.window = page;
    globalThis.__TAURITAVERN_HOST__ = { platform: 'browser', kind: 'server' };
    globalThis.fetch = async (url, { credentials, headers, body, signal }) => {
        assert.equal(credentials, 'same-origin');
        clients.add(headers.get('x-tauritavern-client-id'));
        return rpc(url, JSON.parse(body), signal);
    };
    t.after(() => {
        page.dispatchEvent(new Event('pagehide'));
        globalThis.fetch = originals.fetch;
        globalThis.window = originals.window;
        globalThis.__TAURITAVERN_HOST__ = originals.identity;
        assert.equal(clients.size, 1);
        assert.ok([...clients][0]);
    });
    return page;
}

function stream(signal, opened) {
    return new Response(new ReadableStream({ start(controller) {
        signal.addEventListener('abort', () => controller.error(signal.reason), { once: true });
        opened({ controller, signal });
    } }), { headers: { 'Content-Type': 'application/x-ndjson' } });
}

const definition = { extensionId: 'example', name: 'inspect', description: 'Inspect', inputSchema: { type: 'object' }, contexts: ['session'] };
const toolId = 'extension/example:inspect';

function toolSockets(t, page) {
    const sockets = [];
    const previous = globalThis.WebSocket;
    globalThis.WebSocket = class {
        constructor(url) {
            assert.equal(url.href, 'wss://tt.example/rpc/stream_agent_extension_tool_events');
            sockets.push(this);
        }
        send(text) { page.clients.add(JSON.parse(text).clientId); }
        close() { this.closed = true; }
        ready(connectionId) { this.onopen(); this.message({ type: 'ready', connectionId }); }
        message(record) { this.onmessage({ data: JSON.stringify(record) }); }
        disconnect(code) { this.onclose({ code, reason: '' }); }
    };
    t.after(() => { globalThis.WebSocket = previous; });
    return sockets;
}

test('a page restores its WebSocket tool registrations but never replays unfinished work', async t => {
    const registrations = [];
    const replies = [];
    const blocked = Promise.withResolvers();
    const running = Promise.withResolvers();
    const receipt = Promise.withResolvers();
    const restoreReceipt = Promise.withResolvers();
    const page = serverPage(t, (url, args) => {
        switch (url) {
            case '/rpc/register_agent_extension_tool':
                registrations.push(args);
                if (registrations.length === 2) return restoreReceipt.promise;
                break;
            case '/rpc/set_agent_extension_tool_enabled':
                assert.deepEqual(args, { dto: { toolId, enabled: false }, connectionId: 'first', revision: 1 });
                break;
            case '/rpc/resolve_agent_extension_tool_call': replies.push(args.dto); receipt.resolve(); break;
            default: assert.fail(url);
        }
        return Response.json(null);
    });
    const sockets = toolSockets(t, page);
    const tools = createAgentToolsApi({ safeInvoke: invoke });
    let calls = 0;
    const registration = tools.register(definition, ({ value }, context) => {
        calls++;
        if (value === 'pending') { running.resolve(context.signal); return blocked.promise; }
        return value;
    });
    sockets[0].ready('first');
    await registration;
    const send = (id, value) => sockets[0].message({
        type: 'call', requestId: id,
        call: { toolId, runId: 'run', invocationId: 'inv', callId: id, target: { kind: 'session', sessionId: 's' }, arguments: { value } },
    });
    send('one', 7);
    await receipt.promise;
    send('two', 'pending');
    const signal = await running.promise;
    await tools.setEnabled(toolId, false);
    page.dispatchEvent(new Event('pagehide'));
    assert.equal(signal.aborted, true);
    let ready = false;
    const readiness = tools.waitForRegistration([toolId]).then(() => { ready = true; });
    page.dispatchEvent(new Event('pageshow'));
    assert.ok(sockets[0].closed);
    sockets[1].ready('second');
    await tick();
    assert.equal(ready, false, 'the first socket receipt does not make the next socket ready');
    restoreReceipt.resolve(Response.json(null));
    await readiness;
    blocked.resolve('late');
    await tick();
    assert.deepEqual(registrations, [{ definition, connectionId: 'first' }, { definition: { ...definition, enabled: false }, connectionId: 'second' }]);
    assert.equal(calls, 2);
    assert.deepEqual(replies, [{ requestId: 'one', result: { kind: 'value', value: 7, images: [] } }]);
});

test('registration and enable retries keep unrelated callbacks running on the same socket', async t => {
    t.mock.timers.enable({ apis: ['setTimeout'] });
    const attempts = [];
    const changes = [];
    const blocked = Promise.withResolvers();
    const receipt = Promise.withResolvers();
    let revoked = false;
    const page = serverPage(t, (url, args) => {
        if (url === '/rpc/get_client_version') return Response.json({});
        if (url === '/rpc/resolve_agent_extension_tool_call') { receipt.resolve(args.dto); return Response.json(true); }
        if (url === '/rpc/set_agent_extension_tool_enabled') {
            if (revoked) return new Response('Signed out', { status: 401 });
            changes.push(args);
            if (changes.length === 1) throw new TypeError('lost enable receipt');
            return Response.json(null);
        }
        assert.equal(url, '/rpc/register_agent_extension_tool');
        if (args.definition.inputSchema.type !== 'object') return new Response('Invalid tool definition', { status: 400 });
        if (args.definition.name === 'other') {
            attempts.push(args);
            if (attempts.length === 1) return new Response(null, { status: 503 });
        }
        return Response.json(null);
    });
    const sockets = toolSockets(t, page);
    const tools = createAgentToolsApi({ safeInvoke: invoke });
    let signal;
    const registered = tools.register(definition, (_, context) => { signal = context.signal; return blocked.promise; });
    sockets[0].disconnect(1006);
    await tick();
    t.mock.timers.tick(1000);
    sockets[1].ready('healthy');
    await registered;
    sockets[1].message({ type: 'call', requestId: 'running', call: { toolId, arguments: {} } });

    const other = { ...definition, name: 'other' };
    const otherId = 'extension/example:other';
    const execute = () => assert.fail('registration must not execute tools');
    await assert.rejects(tools.register({ ...other, inputSchema: {} }, execute), /Invalid tool definition/);
    const registering = tools.register(other, execute);
    const disabled = tools.setEnabled(otherId, false);
    const enabled = tools.setEnabled(otherId, true);
    await assert.rejects(tools.register(other, execute), /already_registered/);
    await tick();
    assert.equal(signal.aborted, false);
    t.mock.timers.tick(1000);
    await registering;
    await tick();
    assert.equal(signal.aborted, false);
    t.mock.timers.tick(1000);
    await Promise.all([disabled, enabled]);
    assert.deepEqual(attempts, Array(2).fill({ definition: other, connectionId: 'healthy' }));
    assert.deepEqual(changes, [[1, false], [1, false], [2, true]].map(([revision, enabled]) => ({
        connectionId: 'healthy', revision, dto: { toolId: otherId, enabled },
    })));
    blocked.resolve('done');
    assert.deepEqual(await receipt.promise, { requestId: 'running', result: { kind: 'value', value: 'done', images: [] } });

    revoked = true;
    await assert.rejects(tools.setEnabled(otherId, false), /Signed out/);
    await assert.rejects(tools.waitForRegistration([toolId]), /Signed out/);
    t.mock.timers.tick(5000);
    page.dispatchEvent(new Event('pageshow'));
    assert.ok(sockets[1].closed);
    assert.equal(sockets.length, 2);
});

test('HTTP live projections deliver partial UTF-8 records before EOF and stop within a batch on unsubscribe', async t => {
    const opened = Promise.withResolvers();
    serverPage(t, (url, args, signal) => {
        assert.equal(url, '/rpc/stream_agent_run_live_projection');
        assert.deepEqual(args, { dto: { runId: 'run' } });
        return stream(signal, opened.resolve);
    });
    const subscribe = createAgentRunLiveSubscribe({ safeInvoke: invoke });
    const delivered = Promise.withResolvers();
    const updates = [];
    const stop = subscribe('run', update => {
        updates.push(update);
        if (update.type === 'responseAppend') { stop(); delivered.resolve(); }
    }, { onError: delivered.reject });
    const { controller, signal } = await opened.promise;
    const records = [{ type: 'snapshot', calls: [], responses: [] }, { type: 'responseAppend', text: '世界' }, { type: 'remove' }];
    const bytes = encoder.encode('\n' + records.map(record => JSON.stringify(record)).join('\n') + '\n');
    const boundary = bytes.indexOf(encoder.encode('世')[0]) + 1;
    controller.enqueue(bytes.subarray(0, boundary));
    controller.enqueue(bytes.subarray(boundary));
    await delivered.promise;
    assert.equal(signal.aborted, true);
    assert.deepEqual(updates, records.slice(0, 2));
});
