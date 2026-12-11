// @ts-check

import { getServerClientId } from '../../../../tauri-bridge.js';

const POLL_INTERVAL_MS = 1000;

/**
 * One cursor and one live connection per topic. Older servers only expose the tail RPC.
 *
 * @template {{ id: number }} T
 * @param {string} topic
 * @param {(limit: number) => Promise<T[]>} fetchTail
 * @param {number} tailLimit
 */
export function createServerLogSubscribe(topic, fetchTail, tailLimit) {
    // Dev bridges are installed before the page router takes ownership of /api/*.
    const serverFetch = globalThis.fetch.bind(globalThis);
    /** @type {Set<(entry: T) => void>} */
    const subscribers = new Set();
    /** @type {{ controller: AbortController, ready: Promise<void> } | undefined} */
    let active;

    /** @param {AbortSignal} signal */
    async function start(signal) {
        let lastId = (await fetchTail(1)).at(-1)?.id ?? 0;
        let poll = false;
        /** @type {ReturnType<typeof setTimeout> | undefined} */
        let timer;
        signal.addEventListener('abort', () => clearTimeout(timer), { once: true });

        /** @param {T[]} entries */
        function deliver(entries) {
            for (const entry of entries) {
                if (signal.aborted || entry.id <= lastId) continue;
                lastId = entry.id;
                for (const handler of subscribers) {
                    try { handler(entry); } catch (error) { console.warn('Log subscriber failed:', error); }
                }
            }
        }

        async function receive() {
            if (signal.aborted) return;
            try {
                if (poll) {
                    deliver(await fetchTail(tailLimit));
                } else {
                    const response = await serverFetch(`/api/tauritavern/events?topic=${topic}&afterId=${lastId}`, {
                        signal, credentials: 'same-origin', headers: { Accept: 'text/event-stream', 'x-tauritavern-client-id': getServerClientId() },
                    });
                    if (response.status === 401 || response.status === 403) return;
                    if ([404, 405, 501].includes(response.status) || (response.ok && !response.headers.get('content-type')?.startsWith('text/event-stream'))) {
                        await response.body?.cancel();
                        poll = true;
                    } else {
                        if (!response.ok || !response.body) throw new Error(`Log stream failed: HTTP ${response.status}`);
                        const { default: EventSourceStream } = await import('../../../../scripts/sse-stream.js');
                        const body = /** @type {ReadableStream<BufferSource>} */ (response.body);
                        const reader = body.pipeThrough(new EventSourceStream()).getReader();
                        try {
                            while (!signal.aborted) {
                                const { value, done } = await reader.read();
                                if (done) return; // The server closes cleanly on logout or session expiry.
                                deliver(JSON.parse(value.data));
                            }
                        } finally {
                            await reader.cancel();
                        }
                    }
                }
            } catch (error) {
                if (signal.aborted) return;
                if (error && typeof error === 'object' && 'status' in error && (error.status === 401 || error.status === 403)) return;
                console.warn('[TauriTavern] Log subscription failed:', error);
            }
            if (!signal.aborted) timer = setTimeout(receive, POLL_INTERVAL_MS);
        }
        void receive();
    }

    /**
     * @param {(entry: T) => void} handler
     * @returns {Promise<() => Promise<void>>}
     */
    return async function subscribe(handler) {
        if (typeof handler !== 'function') {
            throw new Error('handler must be a function');
        }

        /** @param {T} entry */
        const listener = entry => handler(entry);
        subscribers.add(listener);
        if (!active) {
            const controller = new AbortController();
            active = { controller, ready: start(controller.signal) };
        }
        const connection = active;
        const unsubscribe = async () => {
            if (!subscribers.delete(listener) || subscribers.size || active !== connection) return;
            connection.controller.abort();
            active = undefined;
        };
        try {
            await connection.ready;
        } catch (error) {
            await unsubscribe();
            throw error;
        }
        return unsubscribe;
    };
}
