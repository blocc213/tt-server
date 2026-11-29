// @ts-check

/** @typedef {'windows' | 'macos' | 'linux' | 'android' | 'ios' | 'ohos' | 'browser'} HostPlatform */
/** @typedef {{ platform: HostPlatform, kind: 'desktop' | 'mobile' | 'server' }} HostIdentity */

/** @returns {Readonly<HostIdentity>} */
function identity() {
    const value = globalThis.__TAURITAVERN_HOST__;
    if (!value) {
        throw new Error('TauriTavern host identity is missing');
    }
    return value;
}

/** A plain browser served by the HTTP server host gets no injected identity. */
export function installServerHostIdentity() {
    if (!globalThis.__TAURITAVERN_HOST__) {
        globalThis.__TAURITAVERN_HOST__ = Object.freeze({ platform: 'browser', kind: 'server' });
    }
}

export function hostPlatform() { return identity().platform; }
export function isMobileHost() { return identity().kind === 'mobile'; }
/** False until an identity exists: a plain browser gets one only after init.js. */
export function isServerHost() { return globalThis.__TAURITAVERN_HOST__?.kind === 'server'; }
export function isDesktopHost() { return identity().kind === 'desktop'; }
