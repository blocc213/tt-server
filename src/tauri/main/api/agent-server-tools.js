import { getServerClientId, invoke } from '../../../tauri-bridge.js';
import { connectAgentStream, isRetryableAgentStreamError } from './agent-server-stream.js';

// Only definitions and enable changes survive a reconnect. A fresh connection ID
// prevents delayed HTTP requests from changing the next socket's registrations.
export function createServerToolRegistry(dispatch, cancelPending) {
    const tools = new Map();
    const waiters = new Set();
    let connection = null;
    let started = false;
    let terminalError;

    function notifyRegistrations() {
        for (const wake of waiters) wake();
        waiters.clear();
    }

    function remove(id, tool, error) {
        tools.delete(id);
        if (tool.registration) tool.registration.reject(error);
        else console.error(`[AgentTools] Lost registration for ${id}`, error);
        for (const change of tool.changes) change.reject(error);
        notifyRegistrations();
    }

    async function sync(id, tool, current) {
        if (!current || connection !== current || tool.retry || tool.syncing === current) return;
        tool.syncing = current;
        const { connectionId, signal } = current;
        function retryOrStop(error) {
            if (connection !== current) return true;
            if (error.status === 401 || error.status === 403) {
                current.fail(error);
                return true;
            }
            if (!isRetryableAgentStreamError(error)) return false;
            // Retry just this tool. A lost HTTP receipt says nothing about its socket.
            tool.retry = setTimeout(() => {
                tool.retry = null;
                void sync(id, tool, current);
            }, 1000);
            return true;
        }
        try {
            if (tool.registered !== current) {
                await invoke('register_agent_extension_tool', { definition: tool.definition, connectionId }, { signal });
                if (connection !== current) return;
                tool.registered = current;
                tool.registration?.resolve();
                tool.registration = null;
                notifyRegistrations();
            }
            while (tool.changes.length) {
                const change = tool.changes[0];
                try {
                    await invoke('set_agent_extension_tool_enabled', { dto: { toolId: id, enabled: change.enabled }, connectionId, revision: change.revision }, { signal });
                } catch (error) {
                    if (retryOrStop(error)) return;
                    tool.changes.shift().reject(error);
                    continue;
                }
                if (connection !== current) return;
                tool.definition.enabled = change.enabled;
                tool.changes.shift().resolve();
            }
        } catch (error) {
            if (!retryOrStop(error)) remove(id, tool, error);
        } finally {
            if (tool.syncing === current) tool.syncing = null;
        }
    }

    async function connect(signal) {
        const url = new URL('/rpc/stream_agent_extension_tool_events', window.location.href);
        url.protocol = url.protocol === 'https:' ? 'wss:' : 'ws:';
        const socket = new WebSocket(url);
        let current;
        let timer;
        try {
            await new Promise((_, reject) => {
                const fail = error => {
                    if (current && connection === current) {
                        connection = null;
                        for (const tool of tools.values()) {
                            clearTimeout(tool.retry);
                            tool.retry = null;
                        }
                        cancelPending();
                    }
                    reject(error);
                };
                signal.addEventListener('abort', () => {
                    fail(signal.reason);
                    socket.close();
                }, { once: true });
                timer = setTimeout(() => fail(new TypeError('Agent tool socket did not become ready')), 15000);
                socket.onopen = () => {
                    try { socket.send(JSON.stringify({ clientId: getServerClientId() })); }
                    catch (error) { fail(error); }
                };
                socket.onmessage = ({ data }) => {
                    if (signal.aborted) return;
                    try {
                        const event = JSON.parse(data);
                        if (!current) {
                            if (event.type !== 'ready' || typeof event.connectionId !== 'string' || !event.connectionId) throw new Error('Invalid Agent tool socket handshake');
                            clearTimeout(timer);
                            current = connection = { signal, connectionId: event.connectionId, fail };
                            for (const [id, tool] of tools) void sync(id, tool, current);
                        } else if (connection === current) {
                            dispatch(event, tools.get(event.call?.toolId)?.execute);
                        }
                    } catch (error) { fail(error); }
                };
                socket.onclose = ({ code, reason }) => {
                    const message = `Agent tool socket closed (${code}): ${reason}`;
                    fail([1001, 1005, 1006, 1011, 1012, 1013].includes(code) ? new TypeError(message) : new Error(message));
                };
            });
        } catch (error) {
            clearTimeout(timer);
            socket.onmessage = socket.onopen = socket.onclose = null;
            socket.close();
            // Browsers hide HTTP status on a rejected upgrade. Use an authenticated
            // RPC to distinguish a signed-out page from a retryable network failure.
            if (!signal.aborted && !current && isRetryableAgentStreamError(error)) {
                await invoke('get_client_version', {}, { signal });
            }
            throw error;
        }
    }

    return {
        /** @param {string[]} toolIds */
        async waitForRegistration(toolIds) {
            for (;;) {
                if (terminalError) throw terminalError;
                let ready = true;
                for (const id of toolIds) {
                    const tool = tools.get(id);
                    if (!tool) throw new Error(`extension.tool_not_registered: \`${id}\` is not registered by this page`);
                    if (!connection || tool.registered !== connection) ready = false;
                }
                if (ready) return;
                await new Promise(resolve => waiters.add(resolve));
            }
        },
        /** @returns {Promise<void>} */
        async register(definition, execute) {
            if (terminalError) throw terminalError;
            const id = `extension/${definition.extensionId}:${definition.name}`;
            if (tools.has(id)) throw new Error(`extension.tool_already_registered: \`${id}\` is already registered`);
            // Capture the IPC payload before treating transport TypeErrors as retryable.
            const copy = JSON.parse(JSON.stringify(definition));
            return new Promise((resolve, reject) => {
                const tool = { definition: copy, execute, revision: 0, changes: [], registration: { resolve, reject } };
                tools.set(id, tool);
                if (!started) {
                    started = true;
                    connectAgentStream(connect, error => {
                        terminalError = error;
                        for (const [key, entry] of tools) remove(key, entry, error);
                    });
                } else void sync(id, tool, connection);
            });
        },
        /** @returns {Promise<void>} */
        async setEnabled(id, enabled) {
            if (terminalError) throw terminalError;
            const tool = tools.get(id);
            if (!tool) throw new Error(`extension.tool_not_registered: \`${id}\` is not registered by this page`);
            return new Promise((resolve, reject) => {
                tool.changes.push({ enabled, revision: ++tool.revision, resolve, reject });
                void sync(id, tool, connection);
            });
        },
    };
}
