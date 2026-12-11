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

test('HTTP tool calls execute on the page, return results, and never replay unfinished work after reconnect', async t => {
    let streamController;
    const registrations = [];
    const replies = [];
    const blocked = Promise.withResolvers();
    const running = Promise.withResolvers();
    const receipt = Promise.withResolvers();
    const restored = Promise.withResolvers();
    const page = serverPage(t, (url, args, signal) => {
        switch (url) {
            case '/rpc/stream_agent_extension_tool_events':
                return stream(signal, ({ controller }) => { streamController = controller; });
            case '/rpc/register_agent_extension_tool':
                registrations.push(args.definition);
                if (registrations.length === 2) restored.resolve();
                break;
            case '/rpc/set_agent_extension_tool_enabled': break;
            case '/rpc/resolve_agent_extension_tool_call': replies.push(args.dto); receipt.resolve(); break;
            default: assert.fail(url);
        }
        return Response.json(null);
    });
    const tools = createAgentToolsApi({ safeInvoke: invoke });
    let calls = 0;
    await tools.register(definition, ({ value }, context) => {
        calls++;
        if (value === 'pending') { running.resolve(context.signal); return blocked.promise; }
        return value;
    });
    const send = (id, value) => streamController.enqueue(encoder.encode(JSON.stringify({
        type: 'call', requestId: id,
        call: { toolId, runId: 'run', invocationId: 'inv', callId: id, target: { kind: 'session', sessionId: 's' }, arguments: { value } },
    }) + '\n'));
    send('one', 7);
    await receipt.promise;
    send('two', 'pending');
    const signal = await running.promise;
    await tools.setEnabled(toolId, false);
    page.dispatchEvent(new Event('pagehide'));
    assert.equal(signal.aborted, true);
    page.dispatchEvent(new Event('pageshow'));
    await restored.promise;
    blocked.resolve('late');
    await tick();
    assert.deepEqual(registrations, [definition, { ...definition, enabled: false }]);
    assert.equal(calls, 2);
    assert.deepEqual(replies, [{ requestId: 'one', result: { kind: 'value', value: 7, images: [] } }]);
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
