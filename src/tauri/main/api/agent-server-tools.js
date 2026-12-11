import { invoke } from '../../../tauri-bridge.js';
import { connectAgentStream, openAgentStream, readAgentStream } from './agent-server-stream.js';

// The server owns registrations only while this document's stream is connected.
// Store the acknowledged definitions to restore them, never the tool calls.
export function createServerToolRegistry(dispatch, cancelPending) {
    const tools = new Map();
    let connection;
    let started = false;

    async function connect(signal) {
        signal.addEventListener('abort', cancelPending, { once: true });
        const ready = openAgentStream('stream_agent_extension_tool_events', {}, signal).then(async reader => {
            await Promise.all([...tools.values()].filter(tool => tool.registered).map(({ definition }) =>
                invoke('register_agent_extension_tool', { definition }, { signal })));
            return reader;
        });
        connection = { signal, ready };
        try {
            const reader = await ready;
            await readAgentStream(reader, event => {
                if (!signal.aborted) dispatch(event, tools.get(event.call?.toolId)?.execute);
            });
        } finally {
            if (connection?.signal === signal) {
                connection = null;
                cancelPending();
            }
        }
    }

    async function connectedSignal() {
        if (!started) {
            started = true;
            connectAgentStream(connect, error => console.error('[AgentTools] Event stream failed', error));
        }
        const current = connection;
        if (!current) throw new Error('Agent tool stream is not connected');
        await current.ready;
        current.signal.throwIfAborted();
        return current.signal;
    }

    return {
        async register(definition, execute) {
            const signal = await connectedSignal();
            const id = `extension/${definition.extensionId}:${definition.name}`;
            if (tools.has(id)) throw new Error(`extension.tool_already_registered: \`${id}\` is already registered`);
            const tool = { definition: structuredClone(definition), execute, registered: false };
            tools.set(id, tool);
            try {
                await invoke('register_agent_extension_tool', { definition: tool.definition }, { signal });
                tool.registered = true;
            } catch (error) {
                tools.delete(id);
                throw error;
            }
        },
        async setEnabled(toolId, enabled) {
            const signal = await connectedSignal();
            await invoke('set_agent_extension_tool_enabled', { dto: { toolId, enabled } }, { signal });
            tools.get(toolId).definition.enabled = enabled;
        },
    };
}
