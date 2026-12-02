// @ts-check
import { createByteCommits } from './byte-commit.js';
import { characterAvatarFileNameFromStem } from '../../main/services/characters/character-identity.js';
import { readChatRecords } from '../commands/chat.js';
import { sha256 } from '../../../lib.js';
import { assertHeader, parseJsonlRecord } from '../../../scripts/tauri/chat/jsonl.js';

/** The emulated JSONL reader exposes ST's canonical record serialization. @param {any[]} chat */
function revision(chat) {
    const encoder = new TextEncoder();
    const digest = sha256.create();
    let byte_len = 0;
    for (let i = 0; i < chat.length; i++) {
        if (i) { digest.update('\n'); byte_len++; }
        const bytes = encoder.encode(JSON.stringify(chat[i]));
        digest.update(bytes);
        byte_len += bytes.byteLength;
    }
    return { byte_len, sha256: digest.hex() };
}

/** @param {any[]} current @param {any} edits @param {string} text */
function applyPatch(current, edits, text) {
    const lines = text === '' ? [] : text.split('\n');
    const chat = [];
    let from = 0;
    let insert = 0;
    if (!Array.isArray(edits)) throw { BadRequest: 'Missing record edits' };
    for (const { at, remove, insertCount } of edits) {
        if (![at, remove, insertCount].every(n => Number.isSafeInteger(n) && n >= 0) || at < from
            || at + remove > current.length || insert + insertCount > lines.length || (!remove && !insertCount)) {
            throw { BadRequest: 'Invalid record edit range' };
        }
        while (from < at) chat.push(current[from++]);
        from += remove;
        for (let i = 0; i < insertCount; i++, insert++) chat.push(parseJsonlRecord(lines[insert], insert + 1));
    }
    if (insert !== lines.length) throw { BadRequest: 'Unexpected inserted records' };
    while (from < current.length) chat.push(current[from++]);
    if (!chat.length) throw { BadRequest: 'Chat payload must contain a header' };
    assertHeader(chat[0]);
    return chat;
}

/** @param {ReturnType<import('../backend.js').createBackend>} backend @returns {import('../install.js').CommandHandlers} */
export function createChatCommits(backend) {
    const { request } = backend;
    const commits = createByteCommits();
    return {
        begin_chat_commit: ({ target, operation, baseVersion, isNew }) => {
            if (target.kind !== 'character' || operation.coldSourceId != null) {
                throw { Unsupported: 'Web Host supports character chat commits without cold swipe resources' };
            }
            if (operation.kind === 'recordPatch' && !baseVersion) throw { BadRequest: 'Record patch requires a base version' };
            return commits.begin({ target, operation, baseVersion, isNew });
        },
        append_chat_commit_chunk: commits.append,
        finish_chat_commit: args => {
            const { metadata: { target, operation, baseVersion, isNew }, text } = commits.finish(args);
            const address = { avatar_url: characterAvatarFileNameFromStem(target.characterId), file_name: target.fileName };
            const current = readChatRecords(backend, address);
            if (!(operation.kind === 'payload' && operation.force) && (baseVersion || isNew)) {
                const version = current && revision(current);
                if (isNew ? current !== null : !version || version.byte_len !== baseVersion.byte_len || version.sha256 !== baseVersion.sha256) {
                    throw { Conflict: 'Chat changed since it was loaded' };
                }
            }
            const integrity = current?.[0]?.chat_metadata?.integrity;
            let chat;
            let force = false;
            switch (operation.kind) {
                case 'payload':
                    chat = text.split('\n').filter(Boolean).map(line => JSON.parse(line));
                    force = operation.force;
                    break;
                case 'recordPatch':
                    if (!current) throw { Conflict: 'Chat changed since it was loaded' };
                    chat = applyPatch(current, operation.edits, text);
                    break;
                case 'metadata':
                case 'metadataExtension': {
                    if (current === null || current.length === 0) throw { NotFound: `Chat not found: ${target.fileName}` };
                    chat = current;
                    const metadata = JSON.parse(text);
                    const header = chat[0];
                    if (operation.kind === 'metadata') {
                        header.chat_metadata = metadata;
                    } else {
                        const extensions = header.chat_metadata.extensions ??= {};
                        if (metadata === null) delete extensions[operation.namespace];
                        else extensions[operation.namespace] = metadata;
                    }
                    break;
                }
                default: throw { BadRequest: `Unknown chat commit operation: ${operation.kind}` };
            }
            if (!force && integrity != null && integrity !== chat[0]?.chat_metadata?.integrity) {
                throw { BadRequest: 'integrity' };
            }
            request('/api/chats/save', JSON.stringify({ ...address, chat, force }));
            return { version: revision(chat) };
        },
        abort_chat_commit: commits.abort,
    };
}
