import { isServerEnv } from '../tauri-bridge.js';
import { createFileStagingService } from '../tauri/main/services/files/file-staging-service.js';

/** Hand the URL to the browser's download manager; it owns the transfer from here. */
export function downloadInBrowser(url, fileName) {
    const anchor = document.createElement('a');
    anchor.href = url;
    anchor.download = fileName;
    document.body.append(anchor);
    anchor.click();
    anchor.remove();
}

/** @returns {Promise<{ delivered: boolean }>} */
export async function deliverBlob(blob, fileName) {
    const payload = blob instanceof Blob ? blob : new Blob([blob ?? '']);
    if (isServerEnv()) {
        const url = URL.createObjectURL(payload);
        try {
            downloadInBrowser(url, fileName);
            return { delivered: true }; // The prepared Blob was handed to the browser.
        } finally {
            setTimeout(() => URL.revokeObjectURL(url), 60000);
        }
    }
    const { safeInvoke } = window.__TAURITAVERN__.invoke;
    const staging = createFileStagingService({ safeInvoke });
    const path = await staging.stageBlob(payload, { kind: 'export', preferredName: fileName });
    return safeInvoke('deliver_staged_file', { path, fileName });
}

/**
 * The host downloads and keeps the bytes; the page only names the file from the response type.
 * @param {string} url
 * @param {(mimeType: string) => string} fileNameFor
 * @returns {Promise<{ delivered: boolean }>}
 */
export async function deliverRemoteFile(url, fileNameFor) {
    const { safeInvoke } = window.__TAURITAVERN__.invoke;
    const { downloadId, mimeType } = await safeInvoke('download_remote_file', { url });
    return safeInvoke('deliver_remote_file', { downloadId, fileName: fileNameFor(mimeType ?? '') });
}
