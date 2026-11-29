import { isServerEnv } from '../tauri-bridge.js';
import { createFileStagingService } from '../tauri/main/services/files/file-staging-service.js';

/** @returns {Promise<{ delivered: boolean }>} */
export async function deliverBlob(blob, fileName) {
    const payload = blob instanceof Blob ? blob : new Blob([blob ?? '']);
    if (isServerEnv()) {
        const url = URL.createObjectURL(payload);
        const anchor = document.createElement('a');
        anchor.href = url;
        anchor.download = fileName;
        document.body.append(anchor);
        anchor.click();
        anchor.remove();
        setTimeout(() => URL.revokeObjectURL(url), 60000);
        return { delivered: true };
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
    if (isServerEnv()) {
        const response = await fetch(url);
        if (!response.ok) throw new Error(`Download failed (${response.status})`);
        const blob = await response.blob();
        return deliverBlob(blob, fileNameFor(blob.type));
    }
    const { safeInvoke } = window.__TAURITAVERN__.invoke;
    const { downloadId, mimeType } = await safeInvoke('download_remote_file', { url });
    return safeInvoke('deliver_remote_file', { downloadId, fileName: fileNameFor(mimeType ?? '') });
}
