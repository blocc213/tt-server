import { isServerEnv } from '../../../tauri-bridge.js';
import { registerSystemRoutes } from './system-routes.js';
import { registerBootstrapRoutes } from './bootstrap-routes.js';
import { registerSettingsRoutes } from './settings-routes.js';
import { registerUserRoutes } from './user-routes.js';
import { registerExtensionRoutes } from './extensions-routes.js';
import { registerQuickReplyRoutes } from './quick-replies-routes.js';
import { registerResourceRoutes } from './resource-routes.js';
import { registerCharacterRoutes } from './character-routes.js';
import { registerChatRoutes } from './chat-routes.js';
import { registerBackupsRoutes } from './backups-routes.js';
import { registerAiRoutes } from './ai-routes.js';
import { registerTextCompletionRoutes } from './text-completion-routes.js';
import { registerHordeRoutes } from './horde-routes.js';
import { createGenerationSessions } from '../services/ai/generation-sessions.js';
import { registerTokenizerRoutes } from './tokenizer-routes.js';
import { registerProviderRoutes } from './provider-routes.js';
import { registerSearchRoutes } from './search-routes.js';
import { registerStatsRoutes } from './stats-routes.js';
import { registerWorldInfoRoutes } from './worldinfo-routes.js';
import { registerContentRoutes } from './content-routes.js';
import { registerAssetsRoutes } from './assets-routes.js';
import { registerSdRoutes } from './sd-routes.js';
import { registerTranslateRoutes } from './translate-routes.js';
import { registerTtsRoutes } from './tts-routes.js';
import { registerVectorRoutes } from './vector-routes.js';
import { registerSpriteRoutes } from './sprite-routes.js';
import { registerCorsProxyRoutes } from './cors-proxy-routes.js';

/**
 * Endpoints the page delegates directly to the server. Bootstrap stays
 * in-page on both hosts to normalize shallow character DTOs; generation
 * uses the server's SSE transport.
 */
const SERVER_NATIVE_ENDPOINTS = Object.freeze(new Set([
    '/csrf-token',
    '/api/users/backup',
    '/api/tauritavern/data-migration/export/download',
    '/api/backends/chat-completions/status',
    '/api/backends/chat-completions/generate',
    '/api/backends/chat-completions/cancel',
    '/api/backends/chat-completions/cancel-generation',
    '/api/backends/chat-completions/resume',
]));

// Exact paths only: a prefix would also swallow page-emulated siblings such as
// `/api/backends/chat-completions/bias`, which the server does not serve.
export function isServerNativeEndpoint(pathname) {
    return SERVER_NATIVE_ENDPOINTS.has(pathname);
}

export function registerRoutes(router, context, responses) {
    const generation = createGenerationSessions(context);

    registerSystemRoutes(router, context, responses);
    registerBootstrapRoutes(router, context, responses);
    registerSettingsRoutes(router, context, responses);
    registerUserRoutes(router, context, responses);
    registerQuickReplyRoutes(router, context, responses);
    registerExtensionRoutes(router, context, responses);
    registerResourceRoutes(router, context, responses);
    registerCharacterRoutes(router, context, responses);
    registerChatRoutes(router, context, responses);
    registerBackupsRoutes(router, context, responses);
    registerContentRoutes(router, context, responses);
    registerAssetsRoutes(router, context, responses);
    registerWorldInfoRoutes(router, context, responses);
    registerAiRoutes(router, context, responses, generation);
    registerTextCompletionRoutes(router, context, responses, generation);
    registerHordeRoutes(router, context, responses, generation);
    registerTokenizerRoutes(router, context, responses);
    registerVectorRoutes(router, context, responses);
    registerSpriteRoutes(router, context, responses);
    registerProviderRoutes(router, context, responses);
    registerSearchRoutes(router, context, responses);
    registerSdRoutes(router, context, responses);
    registerTranslateRoutes(router, context, responses);
    registerTtsRoutes(router, context, responses);
    registerStatsRoutes(router, context, responses);
    registerCorsProxyRoutes(router, context);
}

/**
 * True when the in-page router should answer this request.
 *
 * Only explicitly delegated paths bypass the page in server mode.
 */
export function shouldHandleInPage(pathname) {
    return !(isServerEnv() && isServerNativeEndpoint(pathname));
}
