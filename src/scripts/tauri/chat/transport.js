import { hasNativeFileReader, invoke, isServerEnv } from '../../../tauri-bridge.js';
import { stripJsonl } from '../../../tauri/main/kernel/chat-utils.js';
import {
    characterStemFromAvatarFileName,
    hasCharacterAvatarIdentity,
} from '../../../tauri/main/services/characters/character-identity.js';
import { createByteStreamService } from '../../../tauri/main/services/files/byte-stream-service.js';
import { captureChatSnapshot, commitChatMetadata, commitChatPayload } from './commit.js';
import { jsonlStreamToPayload } from './jsonl.js';
import { loadColdChatPayload } from './cold-swipes.js';

const { createByteStream } = createByteStreamService({ invoke });

export const CHAT_COMMIT_REASON = Object.freeze({
    MUTATION: 'mutation',
    PROVIDER_BARRIER: 'providerBarrier',
    GENERATION_CHECKPOINT: 'generationCheckpoint',
    MAINTENANCE: 'maintenance',
});

export function normalizeChatFileName(fileName) {
    return stripJsonl(fileName);
}

/**
 * Chat folders are keyed by the character avatar filename stem.
 * avatarUrl is SillyTavern's avatar_url API field, not a browser asset URL.
 */
export function resolveCharacterDirectoryId(characterName, avatarUrl) {
    if (hasCharacterAvatarIdentity(avatarUrl)) {
        return characterStemFromAvatarFileName(avatarUrl, 'avatar_url', { required: true });
    }

    return String(characterName || '').trim();
}

function characterTarget({ characterName, avatarUrl, fileName }) {
    const characterId = resolveCharacterDirectoryId(characterName, avatarUrl);
    const normalizedFile = normalizeChatFileName(fileName);
    if (!characterId || !normalizedFile.trim()) {
        throw new Error('Invalid character chat target');
    }
    return { kind: 'character', characterId, fileName: normalizedFile };
}

function groupTarget(id) {
    const chatId = normalizeChatFileName(id);
    if (!chatId.trim()) {
        throw new Error('Invalid group chat target');
    }
    return { kind: 'group', chatId };
}

async function loadChatPayload(target, allowNotFound) {
    if (isServerEnv()) {
        const opened = await invoke('open_chat_payload_json', { target, allowNotFound }, { withVersion: true });
        const payload = opened ? await new Response(createByteStream(opened.readerId)).json() : [];
        return captureChatSnapshot(target, payload, opened?.version ?? null);
    }
    const digest = hasNativeFileReader() ? (await import('../../../lib.js')).sha256.create() : undefined;
    const rid = await invoke('open_chat_payload_jsonl', { target, allowNotFound });
    if (rid === null) return captureChatSnapshot(target, [], null);
    let stream = createByteStream(rid);
    let size = 0;
    if (digest) {
        stream = stream.pipeThrough(new TransformStream({ transform(bytes, controller) {
            digest.update(bytes);
            size += bytes.byteLength;
            controller.enqueue(bytes);
        } }));
    }
    const payload = await jsonlStreamToPayload(stream);
    return captureChatSnapshot(target, payload, digest && { byte_len: size, sha256: digest.hex() });
}

export async function loadCharacterChatPayload({ characterName, avatarUrl, fileName, allowNotFound = false, coldSwipes = false }) {
    const target = characterTarget({ characterName, avatarUrl, fileName });
    return coldSwipes ? loadColdChatPayload(target, allowNotFound) : loadChatPayload(target, allowNotFound);
}

export async function saveCharacterChatPayload({ characterName, avatarUrl, fileName, payload, force = false, commitReason = CHAT_COMMIT_REASON.MUTATION }) {
    await commitChatPayload({ target: characterTarget({ characterName, avatarUrl, fileName }), payload, force, commitReason });
}

export async function saveCharacterChatMetadata({ characterName, avatarUrl, fileName, chatMetadata }) {
    await commitChatMetadata({ target: characterTarget({ characterName, avatarUrl, fileName }), chatMetadata });
}

export async function loadGroupChatPayload({ id, allowNotFound = false, coldSwipes = false }) {
    const target = groupTarget(id);
    return coldSwipes ? loadColdChatPayload(target, allowNotFound) : loadChatPayload(target, allowNotFound);
}

export async function saveGroupChatPayload({ id, payload, force = false, commitReason = CHAT_COMMIT_REASON.MUTATION }) {
    await commitChatPayload({ target: groupTarget(id), payload, force, commitReason });
}

export async function saveGroupChatMetadata({ id, chatMetadata }) {
    await commitChatMetadata({ target: groupTarget(id), chatMetadata });
}
