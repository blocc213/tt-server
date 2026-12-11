import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { mkdir, mkdtemp, open, readFile, rm, symlink, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { createInterface } from 'node:readline';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { chromium } from 'playwright';

// Run against a freshly built tauritavern-server. Never read the operator's data directory.
test('assistant tools recover on the current and next socket, migration downloads a ZIP, and SIGTERM drains connected tabs', { timeout: 60_000 }, async t => {
    const root = fileURLToPath(new URL('../../', import.meta.url));
    const temp = await mkdtemp(path.join(tmpdir(), 'tt-browser-'));
    const user = path.join(temp, 'data/default-user');
    await mkdir(user, { recursive: true });
    const settings = JSON.parse(await readFile(path.join(root, 'default/content/settings.json'), 'utf8'));
    await writeFile(path.join(user, 'settings.json'), JSON.stringify({ ...settings, firstRun: false }));
    await symlink(path.join(root, 'default'), path.join(temp, 'default'), 'dir');
    await symlink(path.join(root, 'src/scripts/templates'), path.join(temp, 'frontend-templates'), 'dir');
    const binary = path.resolve(process.env.CARGO_TARGET_DIR ?? path.join(root, 'src-tauri/target'), 'debug/tauritavern-server');
    const server = spawn(binary, ['--data-dir', path.dirname(user), '--frontend-dir', path.join(root, 'src'), '--resources-dir', temp, '--port', '0'], {
        env: { ...process.env, TAURITAVERN_PASSWORD: '', RUST_LOG: 'tauritavern_server=info', NO_COLOR: '1' }, stdio: ['ignore', 'pipe', 'inherit'],
    });
    const exited = new Promise((resolve, reject) => { server.once('error', reject); server.once('exit', resolve); });
    const lines = createInterface({ input: server.stdout });
    const listening = new Promise(resolve => lines.on('line', line => {
        const match = line.match(/listening on (http:\/\/127\.0\.0\.1:\d+)/);
        if (match) resolve(match[1]);
    }));
    t.after(async () => {
        server.kill('SIGKILL');
        await exited.catch(() => {});
        await rm(temp, { recursive: true, force: true });
    });
    const origin = await Promise.race([listening, exited.then(code => { throw new Error(`Server exited before listening: ${code}`); })]);
    const browser = await chromium.launch();
    t.after(() => browser.close());
    const context = await browser.newContext();
    const page = await context.newPage();
    const firstConnection = Promise.withResolvers();
    await page.routeWebSocket('**/rpc/stream_agent_extension_tool_events', socket => {
        const upstream = socket.connectToServer();
        firstConnection.resolve({ socket, upstream });
    });
    const rejected = Promise.withResolvers();
    let offline = true;
    const generations = new Set();
    await page.route('**/rpc/register_agent_extension_tool', async route => {
        const { definition, connectionId } = route.request().postDataJSON();
        if (definition.extensionId === 'in-app-agent') generations.add(connectionId);
        if (offline && definition.extensionId === 'in-app-agent') {
            rejected.resolve();
            return route.fulfill({ status: 503, body: 'temporarily unavailable' });
        }
        return route.continue();
    });
    await page.goto(origin, { waitUntil: 'domcontentloaded' });
    await rejected.promise;
    await page.locator('#advanced-formatting-button .drawer-toggle').click();
    await page.locator('#tt-assistant .ttia-header').waitFor(); // APP_READY must mount before registrations recover.
    const assistantIds = () => page.evaluate(async () => {
        const { tools } = await window.__TAURITAVERN__.api.agent.tools.list({ context: 'session' });
        return tools.filter(tool => tool.extensionId === 'in-app-agent').map(tool => [tool.id, tool.enabled]).sort();
    });
    const expected = ['evaluate', 'interact', 'read_logs', 'snapshot'].map(name => [`extension/in-app-agent:app.${name}`, true]);
    assert.deepEqual(await assistantIds(), []);
    offline = false;
    await t.waitFor(async () => assert.deepEqual(await assistantIds(), expected), { timeout: 10_000 });
    assert.equal(generations.size, 1, 'a registration outage must not replace the socket');

    // Drop both ends of the proxied connection. Do not let the old catalog satisfy the recovery check.
    const { socket, upstream } = await firstConnection.promise;
    await Promise.all([socket.close({ code: 1012 }), upstream.close({ code: 1000 })]);
    await t.waitFor(async () => {
        assert.equal(generations.size, 2);
        assert.deepEqual(await assistantIds(), expected);
    }, { timeout: 10_000 });

    // Seven documents with registered callbacks exceed Chromium's six HTTP/1 slots
    // if callbacks accidentally move back onto permanent fetch requests.
    const tabs = await Promise.all(Array.from({ length: 6 }, () => context.newPage()));
    const firstSocket = tabs[0].waitForEvent('websocket');
    await Promise.all(tabs.map(async tab => {
        await tab.goto(`${origin}/csrf-token`);
        await tab.evaluate(async () => {
            const { installServerHostIdentity } = await import('/scripts/util/host-identity.js');
            installServerHostIdentity();
            const { invoke } = await import('/tauri-bridge.js');
            const { createAgentToolsApi } = await import('/tauri/main/api/agent-tools.js');
            const tools = createAgentToolsApi({ safeInvoke: invoke });
            await tools.register({ extensionId: 'example', name: 'status', description: 'Status', contexts: ['session'], inputSchema: { type: 'object' } }, () => 'ready');
        });
    }));
    const revoked = (await firstSocket).waitForEvent('close');
    const signedOut = await tabs[0].evaluate(async () => {
        const { getServerClientId } = await import('/tauri-bridge.js');
        return (await fetch('/api/logout', { method: 'POST', headers: { 'x-tauritavern-client-id': getServerClientId() } })).ok;
    });
    assert.equal(signedOut, true);
    await revoked;
    const available = await Promise.all(tabs.map(tab => tab.evaluate(async () => {
        const { invoke } = await import('/tauri-bridge.js');
        return (await invoke('list_agent_tools', {})).tools.some(tool => tool.extensionId === 'example');
    })));
    assert.deepEqual(available, [false, true, true, true, true, true]);

    // Chromium owns this GET. Observe its download event without intercepting the transfer.
    await page.bringToFront();
    const download = page.waitForEvent('download', { timeout: 15_000 });
    await page.locator('#extensions-settings-button .drawer-toggle').click();
    await page.locator('#data_migration_settings .inline-drawer-toggle').click();
    await page.locator('#data_migration_export_button').click();
    let archive;
    try {
        archive = await download;
    } catch (cause) {
        throw new Error(`No archive download: ${await page.locator('#data_migration_status').innerText()}`, { cause });
    }
    assert.equal(new URL(archive.url()).pathname, '/api/tauritavern/data-migration/export/download');
    assert.equal(await page.locator('#data_migration_status').innerText(), 'Archive ready. Download requested.');
    const file = await archive.path();
    const zip = await open(file);
    try {
        const header = Buffer.alloc(4);
        await zip.read(header, 0, header.length, 0);
        assert.equal(header.toString('hex'), '504b0304');
    } finally { await zip.close(); }

    // Container stop, with the main page and the other tabs still attached.
    server.kill('SIGTERM');
    assert.equal(await exited, 0);
});
