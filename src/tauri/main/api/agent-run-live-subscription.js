// @ts-check

import { createChannel, isServerEnv } from '../../../tauri-bridge.js';
import { connectAgentStream, openAgentStream, readAgentStream } from './agent-server-stream.js';

/**
 * Native subscriptions own a host resource and Channel. An HTTP subscription owns its fetch;
 * reconnecting starts from the run's current snapshot rather than replaying old deltas.
 * @param {{
 *   safeInvoke: (command: string, args?: any) => Promise<any>;
 *   channelFactory?: (onmessage: (update: any) => void) => any;
 * }} deps
 */
export function createAgentRunLiveSubscribe({ safeInvoke, channelFactory = createChannel }) {
    /** @type {TauriTavernAgentApi['subscribeLiveProjection']} */
    const subscribeLiveProjection = (runId, handler, options = {}) => {
        const normalizedRunId = requireRunId(runId);
        if (typeof handler !== 'function') {
            throw new Error('handler is required');
        }
        const onError = options?.onError;

        let active = true;
        /** @type {number | null} */
        let rid = null;
        /** @type {Promise<void> | null} */
        let closing = null;
        /** @param {TauriTavernAgentRunLiveUpdate} update */
        const deliver = (update) => {
            if (!active) {
                return;
            }
            try {
                handler(update);
            } catch (error) {
                reportError(error, onError);
            }
        };
        if (isServerEnv()) {
            const stop = connectAgentStream(async signal => {
                const reader = await openAgentStream('stream_agent_run_live_projection', { dto: { runId: normalizedRunId } }, signal);
                await readAgentStream(reader, update => { if (!signal.aborted) deliver(update); });
            }, error => reportError(error, onError));
            return () => { active = false; stop(); };
        }
        const close = () => {
            closing ??= Promise.resolve(safeInvoke('plugin:resources|close', { rid }))
                .then(() => undefined, error => reportError(error, onError));
            return closing;
        };

        void (async () => {
            try {
                rid = await safeInvoke('open_agent_run_live_projection', { dto: { runId: normalizedRunId } });
                if (active) {
                    await safeInvoke('stream_agent_run_live_projection', { rid, channel: channelFactory(deliver) });
                }
            } catch (error) {
                if (active) {
                    reportError(error, onError);
                }
            } finally {
                active = false;
                if (rid != null) {
                    await close();
                }
            }
        })();

        return function unsubscribe() {
            active = false;
            if (rid != null) {
                void close();
            }
        };
    };
    return subscribeLiveProjection;
}

function reportError(error, onError) {
    if (typeof onError === 'function') {
        try {
            onError(error);
            return;
        } catch (callbackError) {
            error = callbackError;
        }
    }
    queueMicrotask(() => {
        throw error;
    });
}

function requireRunId(value) {
    const runId = String(value || '').trim();
    if (!runId) {
        throw new Error('runId is required');
    }
    return runId;
}
