import { invoke } from '../../../tauri-bridge.js';

// Keep the RPC's document identity and credentials. One UTF-8 code point or JSON record
// may span several fetch chunks; blank lines are the server's idle keepalives.
/** @param {string} command @param {object} args @param {AbortSignal} signal @returns {Promise<ReadableStreamDefaultReader<string>>} */
export async function openAgentStream(command, args, signal) {
    const body = await invoke(command, args, { signal });
    return body.pipeThrough(new TextDecoderStream('utf-8', { fatal: true })).getReader();
}

/** @param {ReadableStreamDefaultReader<string>} reader @param {(record: any) => void} deliver */
export async function readAgentStream(reader, deliver) {
    let pending = '';
    try {
        for (;;) {
            const { done, value } = await reader.read();
            if (done) {
                if (pending) throw new TypeError('Agent stream disconnected mid-record');
                return;
            }
            const lines = value.split('\n');
            lines[0] = pending + lines[0];
            pending = lines.pop();
            for (const line of lines) {
                if (line.trim()) deliver(JSON.parse(line));
            }
        }
    } finally {
        reader.releaseLock();
    }
}

export function isRetryableAgentStreamError(error) {
    return error instanceof TypeError || error?.name === 'NetworkError' || error?.status === 408 || error?.status === 429 || error?.status >= 500;
}

// Aborting on pagehide releases the server's page ownership even when the document
// enters the back/forward cache. Only that same document may restore it on pageshow.
/** @param {(signal: AbortSignal) => Promise<void>} connect @param {(error: unknown) => void} onError */
export function connectAgentStream(connect, onError) {
    let current;
    let timer;
    function pause() {
        clearTimeout(timer);
        current?.abort();
        current = undefined;
    }
    function stop() {
        pause();
        window.removeEventListener('pagehide', pause);
        window.removeEventListener('pageshow', resume);
    }
    function resume() {
        if (current) return;
        const controller = current = new AbortController();
        void connect(controller.signal).then(() => {
            if (!controller.signal.aborted) stop(); // Clean EOF: projection ended, or session revoked.
        }, error => {
            if (controller.signal.aborted) return;
            pause();
            if (isRetryableAgentStreamError(error)) {
                console.warn('[Agent] Stream interrupted; reconnecting', error);
                timer = setTimeout(resume, 1000);
            } else {
                stop();
                onError(error);
            }
        });
    }
    window.addEventListener('pagehide', pause);
    window.addEventListener('pageshow', resume);
    resume();
    return stop;
}
