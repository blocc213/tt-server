// @ts-check

/**
 * MCP registrations, kept in the store document. A new server starts paused, as on native; using one is not supported.
 * @param {import('../install.js').HostStatePart} part
 * @param {ReturnType<import('../settings.js').createSettings>} settings
 * @returns {import('../install.js').CommandHandlers}
 */
export function createMcpCommands(part, settings) {
    /** @returns {any[]} */
    const servers = () => part.load() ?? [];
    /** @param {any} server @param {boolean} allowKeysExposure */
    function forPage(server, allowKeysExposure) {
        const copy = structuredClone(server);
        if (allowKeysExposure !== true) {
            copy.headers = Object.fromEntries(Object.keys(copy.headers ?? {}).map(name => [name, null]));
        }
        return copy;
    }
    return {
        list_mcp_servers: async () => {
            const { allow_keys_exposure } = await settings.get();
            return { servers: servers().map(server => forPage(server, allow_keys_exposure)), storageIssues: [] };
        },
        create_mcp_server: async ({ dto }) => {
            const server = {
                id: crypto.randomUUID(), displayName: dto.displayName, endpoint: dto.endpoint, headers: structuredClone(dto.headers ?? {}),
                protocolVersion: dto.protocolVersion ?? 'auto', state: 'paused', toolPermissions: {}, toolDescriptionOverrides: {},
            };
            const { allow_keys_exposure } = await settings.get();
            part.save([...servers(), server]);
            return forPage(server, allow_keys_exposure);
        },
    };
}
