// Core Tauri bridge for frontend modules.

import { isServerHost } from './scripts/util/host-identity.js';

function getTauri() {
    if (typeof window === 'undefined') {
        return null;
    }

    return window.__TAURI__ || null;
}

function isPlainObject(value) {
    if (Object.prototype.toString.call(value) !== '[object Object]') {
        return false;
    }
    const prototype = Object.getPrototypeOf(value);
    return prototype === null || prototype === Object.prototype;
}

function withTauriArgumentAliases(args) {
    if (!isPlainObject(args)) {
        return args;
    }

    const aliased = { ...args };
    for (const [key, value] of Object.entries(args)) {
        if (!key.includes('_')) {
            continue;
        }

        const camelCaseKey = key.replace(/_+([a-zA-Z0-9])/g, (_, char) => char.toUpperCase());
        if (!Object.prototype.hasOwnProperty.call(aliased, camelCaseKey)) {
            aliased[camelCaseKey] = value;
        }
    }

    return aliased;
}

export function isServerEnv() {
    return isServerHost()
        || globalThis.__TAURITAVERN_SERVER__ === true
        || globalThis.window?.__TAURITAVERN_SERVER__ === true;
}

/** The native app injected its bridge; the server host serves the same bundle without one. */
export function hasNativeAppBridge() {
    return typeof globalThis.window?.__TAURI_INTERNALS__ !== 'undefined'
        || typeof getTauri()?.core?.invoke === 'function';
}

export function isTauri() { return typeof getTauri()?.core?.invoke === 'function' && !isServerEnv(); }
export function hasBackend() { return isTauri() || isServerEnv(); }

const loadedChatVersions = new Map();
const chatCommitTargets = new Map();
const serverResources = new Set();
let clientId;
export const chatTargetKey = target => JSON.stringify(target.kind === 'group' ? [target.chatId] : [target.characterId, target.fileName]);

// Native JSONL readers expose physical file bytes; emulated hosts may reserialize records.
export function hasNativeFileReader() { return typeof globalThis.window?.__TAURI_INTERNALS__ !== 'undefined'; }

export function getServerClientId() {
    return clientId ??= Array.from(crypto.getRandomValues(new Uint8Array(16)), byte => byte.toString(16).padStart(2, '0')).join('');
}

async function invokeHttp(command, args, options = {}) {
    if (command === 'plugin:resources|close') command = 'close_resource';
    if (command === 'begin_chat_commit') {
        const version = Object.hasOwn(args, 'baseVersion') ? args.baseVersion : loadedChatVersions.get(chatTargetKey(args.target)) ?? null;
        args = { ...args, version, isNew: !version, force: args.operation?.force === true };
    }
    const raw = args instanceof ArrayBuffer || ArrayBuffer.isView(args);
    const headers = new Headers(options.headers);
    headers.set('x-tauritavern-client-id', getServerClientId());
    headers.set('Content-Type', raw ? 'application/octet-stream' : 'application/json');
    const response = await fetch(`${raw ? '/rpc-raw/' : '/rpc/'}${encodeURIComponent(command)}`, {
        method: 'POST', credentials: 'same-origin', headers,
        body: raw ? args : JSON.stringify(withTauriArgumentAliases(args ?? {})),
        signal: options.signal,
    });
    if (!response.ok) {
        const text = await response.text();
        let payload;
        try { payload = JSON.parse(text); } catch { payload = null; }
        const error = new Error(payload?.message || payload?.error || text || response.statusText);
        Object.assign(error, { status: response.status, payload });
        if (response.status === 409 && command.includes('chat_commit')) error.code = 'integrity';
        throw error;
    }
    if (command === 'stream_agent_run_live_projection') {
        if (!response.headers.get('content-type')?.startsWith('application/x-ndjson') || !response.body) {
            await response.body?.cancel();
            throw new Error(`Expected an NDJSON stream for ${command}`);
        }
        return response.body;
    }
    if (command === 'stream_bytes') {
        if (!response.body) throw new Error('Server returned no byte stream');
        serverResources.delete(args.rid);
        return response.body;
    }
    if (response.headers.get('content-type')?.includes('application/octet-stream')) {
        const bytes = await response.arrayBuffer();
        if (command === 'read_bytes' && bytes.byteLength === 0) serverResources.delete(args.rid);
        return bytes;
    }
    const result = response.status === 204 ? undefined : await response.json();
    if (command === 'open_cold_chat' || command === 'open_chat_payload_json') {
        const header = response.headers.get('x-tauritavern-chat-version');
        const version = header ? JSON.parse(header) : result?.version ?? null;
        loadedChatVersions.set(chatTargetKey(args.target), version);
        if (command === 'open_chat_payload_json' && options.withVersion && result != null) {
            serverResources.add(result);
            return { readerId: result, version };
        }
        if (command === 'open_cold_chat' && result) result.version = version;
    }
    if (command === 'begin_chat_commit') chatCommitTargets.set(result.sessionId, args.target);
    if (command === 'finish_chat_commit') {
        const target = chatCommitTargets.get(args.sessionId);
        if (target && result?.version) loadedChatVersions.set(chatTargetKey(target), result.version);
        chatCommitTargets.delete(args.sessionId);
    }
    if (command === 'abort_chat_commit') chatCommitTargets.delete(args.sessionId);
    if (command === 'close_resource') serverResources.delete(args.rid);
    if (command === 'open_cold_chat' && result) { serverResources.add(result.readerId); serverResources.add(result.sourceId); }
    else if (command.startsWith('open_') && Number.isInteger(result)) serverResources.add(result);
    return result;
}

if (typeof globalThis.window?.addEventListener === 'function') {
    window.addEventListener('pagehide', () => {
        if (!isServerEnv() || !clientId) return;
        for (const rid of serverResources) {
            void fetch('/rpc/close_resource', {
                method: 'POST', credentials: 'same-origin', keepalive: true,
                headers: { 'Content-Type': 'application/json', 'x-tauritavern-client-id': clientId },
                body: JSON.stringify({ rid }),
            }).catch(() => {});
        }
        serverResources.clear();
    });
}

export const invoke = (...args) => {
    if (isServerEnv()) return invokeHttp(...args);
    const fn = getTauri()?.core?.invoke;
    if (typeof fn !== 'function') {
        throw new Error('Tauri invoke is unavailable');
    }

    if (args.length === 2 && isPlainObject(args[1])) {
        return fn(args[0], withTauriArgumentAliases(args[1]));
    }

    return fn(...args);
};

function getHostSafeInvoke() {
    if (typeof window === 'undefined') {
        return null;
    }

    const fn = window.__TAURITAVERN__?.invoke?.safeInvoke;
    return typeof fn === 'function' ? fn : null;
}

async function invokeWithHostNormalization(command, args) {
    const safeInvoke = getHostSafeInvoke();
    if (safeInvoke) {
        return safeInvoke(command, args);
    }

    return args === undefined ? invoke(command) : invoke(command, args);
}

export const listen = (...args) => {
    const fn = getTauri()?.event?.listen;
    if (typeof fn !== 'function') {
        throw new Error('Tauri listen is unavailable');
    }
    return fn(...args);
};

export function createChannel(onmessage) {
    const Channel = getTauri()?.core?.Channel;
    if (typeof Channel !== 'function') {
        throw new Error('Tauri Channel is unavailable');
    }

    return new Channel(onmessage);
}

export function getCurrentWindow() {
    const getCurrentWindow = getTauri()?.window?.getCurrentWindow;
    if (typeof getCurrentWindow !== 'function') {
        throw new Error('Tauri window API is unavailable');
    }
    return getCurrentWindow();
}

// Optional plugin: absence is a valid state, not an error.
export function getBarcodeScanner() {
    return getTauri()?.barcodeScanner;
}

export const convertFileSrc = (path, protocol) => {
    const fn = getTauri()?.core?.convertFileSrc;
    if (typeof fn !== 'function') {
        throw new Error('Tauri convertFileSrc is unavailable');
    }
    return fn(path, protocol);
};

export async function getClientVersion() {
    return invoke('get_client_version');
}

export async function checkForUpdate(channel) {
    return invokeWithHostNormalization('check_for_update', { channel });
}

export async function getTauriTavernSettings() {
    return invoke('get_tauritavern_settings');
}

export async function getGenerationNotificationState() {
    return invoke('get_generation_notification_state');
}

export async function getChatBackupStorageStats() {
    return invoke('get_chat_backup_storage_stats');
}

export async function updateTauriTavernSettings(dto) {
    if (!isPlainObject(dto)) {
        throw new Error('Invalid TauriTavern settings DTO');
    }

    return invokeWithHostNormalization('update_tauritavern_settings', { dto });
}

export async function exchangeOpenRouterCode(code, codeVerifier) {
    return invokeWithHostNormalization('exchange_openrouter_code', {
        dto: { code, code_verifier: codeVerifier },
    });
}

export async function getOpenRouterProviders() {
    return invokeWithHostNormalization('get_openrouter_providers');
}

export async function getOpenRouterModelProviders(model) {
    return invokeWithHostNormalization('get_openrouter_model_providers', { dto: { model } });
}

export async function getNanoGptModelProviders(model) {
    return invokeWithHostNormalization('get_nanogpt_model_providers', { dto: { model } });
}

export async function getRuntimePaths() {
    return invoke('get_runtime_paths');
}

/** Saves the folder the user picks as the next data root; `null` when they cancel. */
export async function pickDataRoot() {
    return invokeWithHostNormalization('pick_data_root');
}

export function writeClipboardText(text) {
    if (isServerEnv()) return navigator.clipboard.writeText(text);
    return invoke('plugin:clipboard-manager|write_text', { text });
}

function normalizeExternalUrl(url) {
    const value = String(url instanceof URL ? url.href : url ?? '').trim();
    if (!value) {
        throw new Error('External URL is required');
    }

    try {
        return new URL(value, window.location.href).toString();
    } catch {
        throw new Error(`Invalid external URL: ${value}`);
    }
}

export async function openExternalUrl(url, openWith) {
    if (isServerEnv()) {
        window.open(normalizeExternalUrl(url), '_blank', 'noopener,noreferrer');
        return;
    }
    const href = normalizeExternalUrl(url);
    return invoke('plugin:opener|open_url', {
        url: href,
        with: openWith,
    });
}
