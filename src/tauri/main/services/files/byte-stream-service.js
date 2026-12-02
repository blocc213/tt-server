// @ts-check
import { isServerEnv } from '../../../../tauri-bridge.js';
import { readByteResponse } from '../../kernel/byte-protocol.js';

/**
 * @param {{ invoke: Function }} deps
 */
export function createByteStreamService({ invoke }) {
    if (typeof invoke !== 'function') {
        throw new Error('Tauri invoke API is unavailable');
    }

    /** @param {number} rid */
    function createByteStream(rid) {
        let closed = false;
        const request = isServerEnv() ? new AbortController() : null;
        /** @type {ReadableStreamDefaultReader<Uint8Array> | undefined} */
        let reader;

        async function closeOnce() {
            if (closed) {
                return;
            }

            closed = true;
            await invoke('plugin:resources|close', { rid });
        }

        return new ReadableStream({
            async pull(controller) {
                if (closed) {
                    return;
                }

                try {
                    if (request) {
                        if (!reader) {
                            const body = /** @type {ReadableStream<Uint8Array>} */ (await invoke('stream_bytes', { rid }, { signal: request.signal }));
                            if (closed) { await body.cancel(); return; }
                            reader = body.getReader();
                        }
                        const { done, value } = await reader.read();
                        if (closed) return;
                        if (done) { closed = true; controller.close(); }
                        else controller.enqueue(value);
                        return;
                    }
                    const bytes = readByteResponse(await invoke('read_bytes', { rid }));
                    if (closed) return;
                    if (bytes.byteLength === 0) {
                        await closeOnce();
                        controller.close();
                        return;
                    }

                    controller.enqueue(bytes);
                } catch (error) {
                    try {
                        await closeOnce();
                    } catch (closeError) {
                        throw new AggregateError([error, closeError], 'Failed to read and close resource');
                    }
                    throw error;
                }
            },
            async cancel() {
                request?.abort();
                if (reader) { closed = true; await reader.cancel(); return; }
                await closeOnce();
            },
        });
    }

    /** @param {string} name */
    async function createChatBackupDownloadStream(name) {
        const rid = await invoke('open_chat_backup_download', { name });
        return createByteStream(rid);
    }

    return {
        createChatBackupDownloadStream,
        createByteStream,
    };
}
