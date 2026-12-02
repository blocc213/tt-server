import { invoke } from '../../../tauri-bridge.js';
import { createByteStreamService } from '../../../tauri/main/services/files/byte-stream-service.js';
import { jsonlStreamToPayload } from './jsonl.js';
import { acceptChatSnapshot, captureChatSnapshot, discardChatSnapshot } from './commit.js';

const { createByteStream } = createByteStreamService({ invoke });
const pendingSources = new WeakMap();
let currentSource;
let enabled = false;

export function initializeColdSwipes(settings) {
    enabled = settings.cold_swipes_enabled === true;
}

export function coldSwipesEnabled() {
    return enabled;
}

function closeSource(sourceId) {
    if (sourceId === undefined) return;
    // Cleanup cannot invalidate a successfully loaded chat. Reload also closes page resources natively.
    void invoke('plugin:resources|close', { rid: sourceId }).catch(error => {
        console.warn('Failed to close cold swipe source', error);
    });
}

export function releaseCurrentSwipeSource() {
    acceptChatSnapshot(undefined);
    const previous = currentSource;
    currentSource = undefined;
    closeSource(previous);
}

export function acceptColdChatPayload(payload) {
    acceptChatSnapshot(payload);
    const next = pendingSources.get(payload);
    pendingSources.delete(payload);
    const previous = currentSource;
    currentSource = next;
    if (previous !== next) closeSource(previous);
}

export function discardColdChatPayload(payload) {
    discardChatSnapshot(payload);
    const source = pendingSources.get(payload);
    pendingSources.delete(payload);
    closeSource(source);
}

export async function loadColdChatPayload(target, allowNotFound) {
    const opened = await invoke('open_cold_chat', { target, allowNotFound });
    if (!opened) return captureChatSnapshot(target, [], null);
    try {
        const payload = await jsonlStreamToPayload(createByteStream(opened.readerId));
        if (payload.some((record, index) => index > 0 && record.tt_swipe_cold)) {
            pendingSources.set(payload, opened.sourceId);
        } else {
            closeSource(opened.sourceId);
        }
        return captureChatSnapshot(target, payload, opened.version, pendingSources.has(payload));
    } catch (error) {
        closeSource(opened.sourceId);
        throw error;
    }
}

export async function readColdSwipeRecord(reference) {
    const rid = await invoke('open_cold_swipe_record', reference);
    const records = await jsonlStreamToPayload(createByteStream(rid), { hasHeader: false });
    if (records.length !== 1) throw new Error('Cold swipe source did not return one message');
    return records[0];
}

/** Fill unloaded slots in place; live values and appended slots remain authoritative. */
export async function hydrateMessageSwipes(message) {
    if (!message?.tt_swipe_cold) return;
    const reference = { sourceId: message.tt_swipe_cold.sourceId, record: message.tt_swipe_cold.record };
    const original = await readColdSwipeRecord({ sourceId: reference.sourceId, record: reference.record });
    const current = message.tt_swipe_cold;
    if (!current) return;
    const keys = ['swipes', 'swipe_info'];
    for (const key of keys) {
        if (!Array.isArray(message[key]) || message[key].length < original[key].length) {
            throw new Error('Cold swipe array shortened; load swipes before deleting slots');
        }
    }
    for (const key of keys) {
        for (let i = 0; i < original[key].length; i++) {
            message[key][i] ??= original[key][i];
        }
    }
    delete message.tt_swipe_cold;
}
