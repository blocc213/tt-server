import { invoke } from '../../../tauri-bridge.js';

/** Install before the in-page router so both RPC and direct generation honor endpoint and import-source grants. */
export function installServerEndpointConsent(target = window) {
    const send = target.fetch.bind(target);
    target.fetch = async (input, init) => {
        const url = new URL(typeof input === 'string' || input instanceof URL ? input : input.url, target.location.href);
        if (url.origin !== target.location.origin) return send(input, init);
        // Request bodies may be streams; retain an untouched copy for the single authorized retry.
        const retry = input instanceof Request ? input.clone() : input;
        const response = await send(input, init);
        if (response.status !== 403 || url.pathname === '/rpc/grant_user_endpoint' || url.pathname === '/rpc/grant_import_source') return response;
        let failure;
        try { failure = await response.clone().json(); } catch { return response; }
        if (failure?.error === 'endpoint_authorization_required' && typeof failure.endpoint === 'string') {
            const endpoint = failure.endpoint;
            const warning = `Allow requests to ${endpoint}?\n\nThis endpoint may receive API keys, prompts and chat content. Only allow endpoints you recognize and trust.${endpoint.startsWith('http:') ? '\n\nHTTP is unencrypted: other devices on the network may observe or modify traffic.' : ''}`;
            if (!target.confirm(warning)) return response;
            await invoke('grant_user_endpoint', { endpoint, confirmed: true });
            return send(retry, init);
        }
        if (failure?.error === 'import_source_authorization_required' && typeof failure.source === 'string') {
            const source = failure.source;
            const warning = `Allow importing from ${source}?\n\nA third-party extension can also request this download. Continue only if you are importing from here. Imports from this source will not ask again.${source.startsWith('http:') ? '\n\nHTTP is unencrypted: the download may be observed or modified in transit.' : ''}`;
            if (!target.confirm(warning)) throw new DOMException('Import source authorization cancelled by user', 'AbortError');
            await invoke('grant_import_source', { source, confirmed: true });
            return send(retry, init);
        }
        return response;
    };
}
