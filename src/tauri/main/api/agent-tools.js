// @ts-check

import { extractErrorText } from '../../../scripts/util/command-error-utils.js';
import { createChannel, isServerEnv } from '../../../tauri-bridge.js';
import { createServerToolRegistry } from './agent-server-tools.js';
import { encodeBytesToBase64 } from '../binary-utils.js';

/** @typedef {Parameters<TauriTavernAgentToolsApi['register']>[1]} Execute */
/** @typedef {{ requestId: string; call: Omit<TauriTavernExtensionToolContext, 'signal' | 'attachImage'> & { arguments: Record<string, TauriTavernJsonValue> } }} ToolCall */

/**
 * @param {{
 *   safeInvoke: (command: string, args?: any) => Promise<any>;
 *   channelFactory?: (onmessage: (event: any) => void) => any;
 * }} deps
 * @returns {TauriTavernAgentToolsApi}
 */
export function createAgentToolsApi({ safeInvoke, channelFactory = createChannel }) {
    /** @type {Map<string, AbortController>} */
    const pending = new Map();
    const server = isServerEnv() ? createServerToolRegistry(dispatch, () => {
        for (const controller of pending.values()) controller.abort();
        pending.clear();
    }) : null;
    /** @type {Map<string, Promise<void>>} */
    const nativeRegistrations = new Map();

    /** @param {ToolCall} event @param {Execute | undefined} execute */
    async function executeCall({ requestId, call }, execute) {
        const controller = new AbortController();
        pending.set(requestId, controller);
        try {
            /** @type {Blob[]} */
            const attached = [];
            if (!execute) throw new Error('Extension tool is not registered on this page');
            const value = await execute(call.arguments, {
                runId: call.runId,
                invocationId: call.invocationId,
                callId: call.callId,
                target: call.target,
                signal: controller.signal,
                attachImage: image => { attached.push(image); },
            });
            const images = await Promise.all(attached.map(async image => ({ data: encodeBytesToBase64(await image.arrayBuffer()) })));
            if (controller.signal.aborted) return;
            await safeInvoke('resolve_agent_extension_tool_call', {
                dto: { requestId, result: { kind: 'value', value: value === undefined ? null : value, images } },
            });
        } catch (error) {
            if (controller.signal.aborted) return;
            await safeInvoke('resolve_agent_extension_tool_call', {
                dto: { requestId, result: { kind: 'error', message: extractErrorText(error) } },
            });
        } finally {
            pending.delete(requestId);
        }
    }

    /** @param {any} event @param {Execute | undefined} execute */
    function dispatch(event, execute) {
        if (event.type === 'cancel') {
            pending.get(event.requestId)?.abort();
            pending.delete(event.requestId);
            return;
        }
        if (event.type !== 'call') throw new Error(`Unknown extension tool event: ${event.type}`);
        return executeCall(event, execute).catch(error => {
            console.error('[AgentTools] Failed to submit extension tool result', error);
        });
    }

    return {
        list(options) {
            return options === undefined
                ? safeInvoke('list_agent_tools')
                : safeInvoke('list_agent_tools', { dto: options });
        },
        async waitForRegistration(toolIds) {
            if (server) return server.waitForRegistration(toolIds);
            await Promise.all(toolIds.map(id => {
                const registration = nativeRegistrations.get(id);
                if (!registration) throw new Error(`extension.tool_not_registered: \`${id}\` is not registered by this page`);
                return registration;
            }));
        },
        setEnabled(toolId, enabled) {
            if (server) return server.setEnabled(toolId, enabled);
            return safeInvoke('set_agent_extension_tool_enabled', { dto: { toolId, enabled } });
        },
        async register(definition, execute) {
            if (typeof execute !== 'function') throw new TypeError('An extension tool execute function is required');
            if (server) return server.register(definition, execute);
            const id = `extension/${definition.extensionId}:${definition.name}`;
            if (nativeRegistrations.has(id)) throw new Error(`extension.tool_already_registered: \`${id}\` is already registered`);
            const channel = channelFactory(event => dispatch(event, execute));
            const registration = safeInvoke('register_agent_extension_tool', { definition, channel });
            nativeRegistrations.set(id, registration);
            try { await registration; }
            catch (error) { nativeRegistrations.delete(id); throw error; }
        },
    };
}
