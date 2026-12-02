import { chatTargetKey, invoke } from '../../../tauri-bridge.js';
import { extractErrorText } from '../../util/command-error-utils.js';
import { commitBytes } from '../../../tauri/main/services/files/byte-commit.js';
import { diffRecords, jsonlRecordsToByteChunks, serializeChatPayload } from './jsonl.js';

const INTEGRITY = 'integrity';
const loaded = new WeakMap();
let active;
let recent;

// Only the accepted chat and the most recent candidate retain serialized histories.
function remember(snapshot) {
    if (recent && recent !== active && recent !== snapshot) recent.records = undefined;
    recent = snapshot;
    return snapshot;
}

export function captureChatSnapshot(target, payload, version, projected = false) {
    const records = version && !projected && payload.length ? serializeChatPayload(payload) : undefined;
    loaded.set(payload, remember({ targetKey: chatTargetKey(target), version, records }));
    return payload;
}

export function acceptChatSnapshot(payload) {
    const next = loaded.get(payload);
    if (!next && payload !== undefined) return;
    if (active && active !== next && active !== recent) active.records = undefined;
    active = next;
}

export function discardChatSnapshot(payload) {
    const snapshot = loaded.get(payload);
    if (snapshot && snapshot !== active) snapshot.records = undefined;
    loaded.delete(payload);
}

function snapshotFor(target, payload) {
    const key = chatTargetKey(target);
    const exact = loaded.get(payload);
    if (exact?.targetKey === key) return exact;
    if (active?.targetKey === key) return active;
    return recent?.targetKey === key ? recent : undefined;
}

/**
 * Host commands reject with serde-tagged `CommandError` values: `{ Variant: payload }` plain objects
 * without `message` or `stack`. Every rejection leaves this module as an Error carrying the original
 * value as `cause`; the integrity conflict is the only one callers branch on, through `code`.
 */
function toChatCommitError(error) {
    if (error instanceof Error) {
        return error;
    }
    if (error?.BadRequest === INTEGRITY || typeof error?.Conflict === 'string') {
        return Object.assign(new Error(INTEGRITY, { cause: error }), { code: INTEGRITY });
    }
    return new Error(extractErrorText(error), { cause: error });
}

function invokeChatCommit(...args) {
    return invoke(...args).catch((error) => {
        throw toChatCommitError(error);
    });
}

export async function commitChatMetadata({ target, chatMetadata }) {
    return commitMetadataChange({
        target,
        operation: { kind: 'metadata' },
        records: [serializeJson(chatMetadata)],
        commitReason: 'mutation',
    });
}

export async function commitChatMetadataExtension({ target, namespace, value }) {
    return commitMetadataChange({
        target,
        operation: { kind: 'metadataExtension', namespace },
        records: [serializeJson(value)],
        commitReason: 'mutation',
    });
}

async function commitMetadataChange(args) {
    const snapshot = snapshotFor(args.target);
    const version = snapshot?.version;
    const result = await commitChatRecords(args, version);
    if (snapshot && snapshot.version === version && result?.version) {
        if (snapshot.records && args.operation.kind === 'metadata') {
            const header = JSON.parse(snapshot.records[0]);
            header.chat_metadata = JSON.parse(args.records[0]);
            snapshot.records[0] = JSON.stringify(header);
        } else {
            // Namespace merges use the host's header rules; don't guess the resulting record.
            snapshot.records = undefined;
        }
        snapshot.version = result.version;
    }
}

function serializeJson(value) {
    const text = JSON.stringify(value);
    if (text === undefined) throw new Error('Chat commit value must serialize to JSON');
    return text;
}

/** The capture runs synchronously alongside JSON serialization; one commit has one opened source. */
function coldSourceForPayload(payload) {
    let sourceId;
    for (let index = 1; index < payload.length; index++) {
        const reference = payload[index].tt_swipe_cold;
        if (!reference) continue;
        if (!Number.isInteger(reference.sourceId) || reference.sourceId < 0) {
            throw new Error('Cold swipe message has no source');
        }
        if (sourceId !== undefined && sourceId !== reference.sourceId) {
            throw new Error('Cannot save a chat with mixed cold swipe sources');
        }
        sourceId = reference.sourceId;
    }
    return sourceId;
}

export async function commitChatPayload({ target, payload, force, commitReason }) {
    const records = serializeChatPayload(payload);
    const coldSourceId = coldSourceForPayload(payload);
    const snapshot = snapshotFor(target, payload) ?? remember({ targetKey: chatTargetKey(target) });
    const version = snapshot.version;
    let operation = { kind: 'payload', force, ...(coldSourceId === undefined ? {} : { coldSourceId }) };
    let upload = records;
    if (!force && coldSourceId === undefined && version && snapshot.records) {
        const patch = diffRecords(snapshot.records, records);
        operation = { kind: 'recordPatch', edits: patch.edits };
        upload = patch.inserted;
    }
    const result = await commitChatRecords({ target, operation, records: upload, commitReason }, version);
    if (snapshot.version === version && result?.version) {
        snapshot.version = result.version;
        snapshot.records = coldSourceId === undefined && (snapshot === recent || snapshot === active) ? records : undefined;
    }
}

// Callers capture all payload values as JSON text before this first await.
async function commitChatRecords({ target, operation, records, commitReason }, baseVersion) {
    return commitBytes({
        begin: () => invokeChatCommit('begin_chat_commit', { target, operation, ...(baseVersion === undefined ? {} : { baseVersion, isNew: baseVersion === null }) }),
        frames: maxChunkBytes => jsonlRecordsToByteChunks(records, { maxChunkBytes }),
        append: (body, options) => invokeChatCommit('append_chat_commit_chunk', body, options),
        finish: (sessionId, expectedSize) => invokeChatCommit('finish_chat_commit', {
            sessionId,
            expectedSize,
            commitReason,
        }),
        abort: sessionId => invokeChatCommit('abort_chat_commit', { sessionId }),
    });
}
