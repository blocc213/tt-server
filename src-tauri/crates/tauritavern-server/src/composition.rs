//! Server composition root.
//!
//! Mirrors the Tauri host's service graph for everything a browser can reach.
//! Native-only subsystems (LAN Sync, OS pickers/share sheets, notifications,
//! window control) are intentionally absent rather than stubbed: a server
//! build should fail to expose them, not pretend they work.

use std::path::Path;
use std::sync::Arc;

use tokio::sync::Semaphore;

use tt_adapter_extension::FileExtensionRepository;
use tt_adapter_external_import::{HttpExternalImportDownloader, SiteImportContentResolver};
use tt_adapter_http::HttpClientPool;
use tt_adapter_media::{
    FileAvatarRepository, FileBackgroundRepository, FileImageMetadataRepository,
    FilesystemHostResourceStore, FilesystemUserFileStore, FilesystemUserMediaStore,
    MediaAvatarImageProcessor,
};
use tt_adapter_provider_http::{
    HttpChatCompletionRepository, HttpCorsProxyRepository, HttpHordeRepository,
    HttpProviderMetadataRepository, HttpStableDiffusionRepository, HttpTextCompletionRepository,
    HttpTranslateRepository, HttpTtsRepository,
};
use tt_adapter_storage_core::{
    DataDirectory, FileAssetRepository, FileChatRepository, FileContentRepository,
    FileExtensionStoreRepository, FileGrantRepository, FileGroupRepository,
    FileLlmConnectionRepository, FilePresetRepository, FilePromptCacheRepository,
    FileQuickReplyRepository, FileSecretRepository, FileSettingsRepository, FileThemeRepository,
    chat_directory_identity::new_shared_chat_alias_store_for_user_dir,
    validate_user_settings_blocking,
};
use tt_adapter_storage_userdata::{
    FileAgentProfileRepository, FileAgentRepository, FileCharacterRepository, FileSkillRepository,
    FileWorldInfoRepository, PngCharacterCardEmbedder,
};
use tt_adapter_tokenization::MiktikTokenizerRepository;
use tt_application::services::agent_model_gateway::ChatCompletionAgentModelGateway;
use tt_application::services::agent_profile_diagnostic_service::AgentProfileDiagnosticService;
use tt_application::services::agent_profile_service::AgentProfileService;
use tt_application::services::agent_run_history_service::AgentRunHistoryService;
use tt_application::services::agent_run_retention_automation_service::AgentRunRetentionAutomationService;
use tt_application::services::agent_runtime_service::AgentRuntimeService;
use tt_application::services::agent_workspace_lifecycle_service::{
    AgentRunActivity, AgentWorkspaceLifecycleService,
};
use tt_application::services::asset_service::AssetService;
use tt_application::services::avatar_service::AvatarService;
use tt_application::services::background_service::BackgroundService;
use tt_application::services::character_service::CharacterService;
use tt_application::services::chat_commit_service::ChatCommitService;
use tt_application::services::chat_completion_service::ChatCompletionService;
use tt_application::services::chat_history_coordinator::ChatHistoryCoordinator;
use tt_application::services::chat_service::ChatService;
use tt_application::services::content_service::ContentService;
use tt_application::services::cors_proxy_service::CorsProxyService;
use tt_application::services::data_archive_service::{DataArchiveJobRegistry, DataArchiveService};
use tt_application::services::extension_service::ExtensionService;
use tt_application::services::extension_store_service::ExtensionStoreService;
use tt_application::services::external_import_service::ImportSourceAccessService;
use tt_application::services::generation_runtime::GenerationRuntime;
use tt_application::services::group_chat_service::GroupChatService;
use tt_application::services::group_service::GroupService;
use tt_application::services::horde_service::HordeService;
use tt_application::services::host_resource_service::HostResourceService;
use tt_application::services::image_metadata_service::ImageMetadataService;
use tt_application::services::llm_connection_service::LlmConnectionService;
use tt_application::services::preset_service::PresetService;
use tt_application::services::prompt_assembly_service::PromptAssemblyService;
use tt_application::services::provider_metadata_service::ProviderMetadataService;
use tt_application::services::quick_reply_service::QuickReplyService;
use tt_application::services::secret_service::SecretService;
use tt_application::services::settings_service::{RequestProxyRuntime, SettingsService};
use tt_application::services::skill_service::SkillService;
use tt_application::services::stable_diffusion_service::StableDiffusionService;
use tt_application::services::text_completion_service::TextCompletionService;
use tt_application::services::theme_service::ThemeService;
use tt_application::services::tokenization_service::TokenizationService;
use tt_application::services::translate_service::TranslateService;
use tt_application::services::tts_service::TtsService;
use tt_application::services::user_file_service::UserFileService;
use tt_application::services::user_media_service::UserMediaService;
use tt_application::services::world_info_service::WorldInfoService;
use tt_domain::errors::DomainError;
use tt_domain::ios_policy::{
    IosPolicyActivationReport, IosPolicyScope, resolve_ios_policy_activation_report,
};
use tt_domain::models::settings::TauriTavernSettings;

use crate::archive::{DataDirectoryInitializer, ServerDataArchiveFiles, ServiceCacheReconciler};
use crate::resources::DirectoryResourceStore;

/// Long-lived services shared by every HTTP request. Only services with a
/// browser-reachable handler are built; the app host's graph is the reference
/// when adding more.
pub struct ServerServices {
    pub character_service: Arc<CharacterService>,
    pub chat_service: Arc<ChatService>,
    pub group_chat_service: Arc<GroupChatService>,
    pub asset_service: Arc<AssetService>,
    pub user_media_service: Arc<UserMediaService>,
    pub provider_metadata_service: Arc<ProviderMetadataService>,
    pub stable_diffusion_service: Arc<StableDiffusionService>,
    pub translate_service: Arc<TranslateService>,
    pub tts_service: Arc<TtsService>,
    pub chat_history_coordinator: Arc<ChatHistoryCoordinator>,
    pub chat_commit_service: Arc<ChatCommitService>,
    pub settings_service: Arc<SettingsService>,
    pub secret_service: Arc<SecretService>,
    pub skill_service: Arc<SkillService>,
    pub content_service: Arc<ContentService>,
    pub extension_service: Arc<ExtensionService>,
    pub extension_store_service: Arc<ExtensionStoreService>,
    pub avatar_service: Arc<AvatarService>,
    pub group_service: Arc<GroupService>,
    pub background_service: Arc<BackgroundService>,
    pub image_metadata_service: Arc<ImageMetadataService>,
    pub theme_service: Arc<ThemeService>,
    pub preset_service: Arc<PresetService>,
    pub quick_reply_service: Arc<QuickReplyService>,
    pub agent_profile_service: Arc<AgentProfileService>,
    pub agent_profile_diagnostic_service: Arc<AgentProfileDiagnosticService>,
    pub prompt_assembly_service: Arc<PromptAssemblyService>,
    pub agent_run_history_service: Arc<AgentRunHistoryService>,
    pub agent_run_retention_automation_service: Arc<AgentRunRetentionAutomationService>,
    pub agent_runtime_service: Arc<AgentRuntimeService>,
    pub agent_pages: Arc<crate::agent::BrowserPages>,
    pub chat_completion_service: Arc<ChatCompletionService>,
    pub text_completion_service: Arc<TextCompletionService>,
    pub horde_service: Arc<HordeService>,
    pub cors_proxy_service: Arc<CorsProxyService>,
    pub generation_runtime: Arc<GenerationRuntime>,
    pub import_source_access_service: Arc<ImportSourceAccessService>,
    pub llm_connection_service: Arc<LlmConnectionService>,
    pub tokenization_service: Arc<TokenizationService>,
    pub world_info_service: Arc<WorldInfoService>,
    pub host_resource_service: Arc<HostResourceService>,
    pub user_file_service: Arc<UserFileService>,
    pub data_archive_service: Arc<DataArchiveService>,
    pub ios_policy: IosPolicyActivationReport,
    pub sprite_service: Arc<tt_application::services::sprite_service::SpriteService>,
    pub mcp_service: Arc<tt_application::services::mcp_service::McpService>,
    pub searxng_search_service:
        Arc<tt_application::services::searxng_search_service::SearxngSearchService>,
    pub vector_service: Arc<tt_application::services::vector_service::VectorService>,
    pub database_service: Arc<tt_application::services::database_service::DatabaseService>,
    pub user_endpoint_access_service:
        Arc<tt_application::services::user_endpoint_access_service::UserEndpointAccessService>,
    pub archive_files: Arc<ServerDataArchiveFiles>,
    pub llm_api_logs: Arc<crate::dev_logs::LlmApiLogStore>,
}

const COMMIT_FRAME_BYTES: u64 = 4 * 1024 * 1024;

pub async fn build(
    data_root: &Path,
    resource_root: std::path::PathBuf,
    settings: TauriTavernSettings,
    user_agent: &'static str,
) -> Result<ServerServices, DomainError> {
    let data_directory = DataDirectory::new(data_root.to_path_buf());
    data_directory.initialize().await?;

    let resources = Arc::new(DirectoryResourceStore::new(resource_root.clone()));
    let http_client_pool = Arc::new(HttpClientPool::new(user_agent));
    http_client_pool.apply_request_proxy_settings(&settings.request_proxy)?;

    let data_root = data_directory.root().to_path_buf();
    let default_user_dir = data_directory.default_user().to_path_buf();
    let chat_aliases = new_shared_chat_alias_store_for_user_dir(data_directory.default_user());
    let page_generation =
        Arc::new(tt_adapter_storage_core::commit_stage::PageGeneration::default());

    let file_chat_repository = Arc::new(FileChatRepository::with_chat_aliases_and_backup_settings(
        data_directory.characters().to_path_buf(),
        data_directory.chats().to_path_buf(),
        data_directory.group_chats().to_path_buf(),
        data_directory.backups().to_path_buf(),
        chat_aliases.clone(),
        settings.chat_backups,
        page_generation.clone(),
        COMMIT_FRAME_BYTES,
    ));
    file_chat_repository
        .cleanup_orphaned_chat_commit_staging()
        .await;

    let character_repository = Arc::new(FileCharacterRepository::with_chat_repository(
        data_directory.characters().to_path_buf(),
        data_directory.chats().to_path_buf(),
        data_directory.default_avatar().to_path_buf(),
        Arc::new(MediaAvatarImageProcessor),
        chat_aliases,
        file_chat_repository.clone(),
    ));

    let content_repository = Arc::new(FileContentRepository::new(
        resources.clone(),
        data_root.clone(),
        default_user_dir.clone(),
    ));
    let preset_repository = Arc::new(FilePresetRepository::new(
        resources.clone(),
        default_user_dir.clone(),
        content_repository.clone(),
    ));
    use tt_ports::bundled_resource::BundledResourceStore;
    let defaults = tt_domain::json_document::JsonDocument::parse(
        &resources.read_bytes("default/content/settings.json")?,
    )
    .map_err(|error| DomainError::InvalidData(format!("Invalid bundled settings: {error}")))?;
    let settings_repository = Arc::new(FileSettingsRepository::new(
        data_directory.settings().to_path_buf(),
        defaults,
        settings.clone(),
        page_generation.clone(),
        COMMIT_FRAME_BYTES,
    ));
    settings_repository.cleanup_orphaned_commit_staging().await;
    settings_repository.migrate_legacy_snapshots().await;
    use tt_ports::repositories::settings_repository::SettingsRepository;
    settings_repository.load_user_settings().await?;
    let persona_root = default_user_dir.clone();
    tokio::task::spawn_blocking(move || {
        tt_adapter_media::persona_cards::migrate_personas(&persona_root, &persona_root)
    })
    .await
    .map_err(|error| DomainError::InternalError(error.to_string()))??;
    let secret_repository = Arc::new(FileSecretRepository::new(
        default_user_dir.join("secrets.json"),
    ));
    let world_info_repository = Arc::new(FileWorldInfoRepository::new(
        data_directory.default_user().join("worlds"),
        page_generation.clone(),
        COMMIT_FRAME_BYTES,
    ));
    world_info_repository
        .cleanup_orphaned_commit_staging()
        .await;
    let file_agent_repository = Arc::new(FileAgentRepository::new(
        data_root.join("_tauritavern").join("agent-workspaces"),
    ));
    let agent_profile_repository = Arc::new(FileAgentProfileRepository::new(
        data_root.join("_tauritavern").join("agent-profiles"),
    ));
    let llm_connection_repository = Arc::new(FileLlmConnectionRepository::new(
        data_root.join("_tauritavern").join("llm-connections"),
    ));
    let builtin_skills = resource_root.join("default/skills");
    if !builtin_skills.is_dir() {
        return Err(DomainError::NotFound(format!(
            "Packaged builtin Skills directory not found: {}",
            builtin_skills.display()
        )));
    }
    let skill_repository = Arc::new(FileSkillRepository::new(
        data_root.join("_tauritavern").join("skills"),
        builtin_skills,
    ));
    let prompt_cache_repository = Arc::new(FilePromptCacheRepository::new(
        data_root.join("_tauritavern").join("prompt-cache"),
    ));

    let llm_api_logs = Arc::new(crate::dev_logs::LlmApiLogStore::new(
        settings.dev.effective_llm_api_keep(),
    ));
    let chat_completion_repository =
        Arc::new(crate::llm_logging::ConsoleChatCompletionRepository::new(
            Arc::new(HttpChatCompletionRepository::new(http_client_pool.clone())),
            llm_api_logs.clone(),
        ));
    let provider_metadata_service = Arc::new(ProviderMetadataService::new(
        Arc::new(HttpProviderMetadataRepository::new(
            http_client_pool.clone(),
        )),
        secret_repository.clone(),
        resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None)?,
    ));
    let stable_diffusion_service = Arc::new(StableDiffusionService::new(
        Arc::new(HttpStableDiffusionRepository::new(
            http_client_pool.clone(),
            default_user_dir.join("user").join("workflows"),
        )),
        secret_repository.clone(),
    ));
    let translate_service = Arc::new(TranslateService::new(
        Arc::new(HttpTranslateRepository::new(http_client_pool.clone())),
        secret_repository.clone(),
    ));
    let tts_service = Arc::new(TtsService::new(
        Arc::new(HttpTtsRepository::new(http_client_pool.clone())),
        secret_repository.clone(),
    ));
    let external_import_downloader: Arc<dyn tt_ports::external_import::ExternalImportDownloader> =
        Arc::new(HttpExternalImportDownloader::new(http_client_pool.clone()));
    let asset_service = Arc::new(AssetService::new(
        Arc::new(FileAssetRepository::new(
            default_user_dir.clone(),
            default_user_dir.join("assets"),
            default_user_dir.join("characters"),
        )),
        external_import_downloader.clone(),
    ));
    let user_media_service = Arc::new(UserMediaService::new(Arc::new(
        FilesystemUserMediaStore::from_data_root(&data_root),
    )));

    // Services. Ordering follows the Tauri host so the two graphs stay comparable.
    let content_service = Arc::new(ContentService::new(
        content_repository.clone(),
        external_import_downloader.clone(),
        Arc::new(SiteImportContentResolver::new(
            external_import_downloader.clone(),
        )),
        Arc::new(PngCharacterCardEmbedder::new(Arc::new(
            MediaAvatarImageProcessor,
        ))),
    ));
    let local_mutation_gate = Arc::new(Semaphore::new(1));
    let extension_service = Arc::new(ExtensionService::new(
        Arc::new(FileExtensionRepository::new(
            default_user_dir.join("extensions"),
            data_directory.global_extensions().to_path_buf(),
            data_directory.extension_sources().to_path_buf(),
            http_client_pool.clone(),
        )),
        local_mutation_gate,
    ));
    let extension_store_repository = Arc::new(FileExtensionStoreRepository::new(
        data_root.join("_tauritavern").join("extension-store"),
        data_root.join(".staging/extension-store"),
        page_generation,
        COMMIT_FRAME_BYTES,
    ));
    extension_store_repository
        .cleanup_orphaned_commit_staging()
        .await;
    let extension_store_service = Arc::new(ExtensionStoreService::new(extension_store_repository));
    let avatar_service = Arc::new(AvatarService::new(Arc::new(FileAvatarRepository::new(
        default_user_dir.join("User Avatars"),
    ))));
    let image_metadata_repository = Arc::new(FileImageMetadataRepository::new(
        default_user_dir.clone(),
        data_directory.default_user().join("backgrounds"),
    ));
    let image_metadata_service =
        Arc::new(ImageMetadataService::new(image_metadata_repository.clone()));
    let background_service = Arc::new(BackgroundService::new(
        Arc::new(FileBackgroundRepository::new(
            data_directory.default_user().join("backgrounds"),
        )),
        image_metadata_repository,
    ));
    let theme_service = Arc::new(ThemeService::new(Arc::new(FileThemeRepository::new(
        default_user_dir.join("themes"),
    ))));
    let preset_service = Arc::new(PresetService::new(preset_repository.clone()));
    let quick_reply_service = Arc::new(QuickReplyService::new(Arc::new(
        FileQuickReplyRepository::new(data_directory.default_user().join("QuickReplies")),
    )));
    let skill_service = Arc::new(SkillService::with_external_import_downloader(
        skill_repository,
        external_import_downloader,
    ));
    let llm_connection_service = Arc::new(LlmConnectionService::new(
        llm_connection_repository,
        settings_repository.clone(),
    ));
    // The server never runs under the iOS distribution policy; take the unrestricted
    // baseline rather than inventing a server-specific capability matrix.
    let ios_policy = resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None)?;
    // No native background runtime: browser-side background generation is the
    // server's own job registry (`crate::background`).
    let generation_runtime = Arc::new(GenerationRuntime::new(
        None,
        settings.generation_notifications_enabled,
    ));
    let chat_completion_service = Arc::new(ChatCompletionService::new(
        chat_completion_repository,
        secret_repository.clone(),
        settings_repository.clone(),
        prompt_cache_repository,
        generation_runtime.clone(),
        ios_policy.clone(),
    ));
    let text_completion_service = Arc::new(TextCompletionService::new(
        Arc::new(HttpTextCompletionRepository::new(http_client_pool.clone())),
        secret_repository.clone(),
        generation_runtime.clone(),
        ios_policy.clone(),
    ));
    let horde_service = Arc::new(HordeService::new(
        Arc::new(HttpHordeRepository::new(
            http_client_pool.clone(),
            crate::product::HORDE_CLIENT_AGENT,
        )),
        secret_repository.clone(),
        generation_runtime.clone(),
        ios_policy.clone(),
    ));
    let cors_proxy_service = Arc::new(CorsProxyService::new(Arc::new(
        HttpCorsProxyRepository::new(http_client_pool.clone()),
    )));

    let tokenization_service = Arc::new(TokenizationService::new(Arc::new(
        MiktikTokenizerRepository::new(
            data_root.join("_cache/tokenizers"),
            http_client_pool.clone(),
        ),
    )));
    let user_endpoint_access_service = Arc::new(
        tt_application::services::user_endpoint_access_service::UserEndpointAccessService::initialize(
            Arc::new(FileGrantRepository::new(
                data_root.join(".server-security/user-endpoint-grants.json"),
            )),
            http_client_pool.clone(),
        ).await,
    );
    let import_source_access_service = Arc::new(
        ImportSourceAccessService::initialize(Arc::new(FileGrantRepository::new(
            data_root.join(".server-security/import-source-grants.json"),
        )))
        .await,
    );
    let mcp_service = Arc::new(tt_application::services::mcp_service::McpService::new(
        Arc::new(tt_adapter_storage_core::FileMcpServerRepository::new(
            data_root.join("_tauritavern/mcp"),
        )),
        Arc::new(tt_adapter_mcp::RmcpMcpGateway::new(
            http_client_pool.clone(),
        )),
        settings.allow_keys_exposure,
    ));
    let searxng_search_service = Arc::new(
        tt_application::services::searxng_search_service::SearxngSearchService::new(Arc::new(
            tt_adapter_provider_http::HttpSearxngSearchRepository::new(http_client_pool.clone()),
        )),
    );
    let vector_service = Arc::new(
        tt_application::services::vector_service::VectorService::new(
            Arc::new(tt_adapter_vector::RedbVectorRepository::new(
                default_user_dir.join("vectors/tauritavern-v1.redb"),
            )),
            Arc::new(tt_adapter_provider_http::HttpEmbeddingRepository::new(
                http_client_pool.clone(),
            )),
            Arc::new(tt_adapter_vector::CandleLocalEmbeddingRepository::new(
                data_root.join("_cache/embedding-models"),
                http_client_pool.clone(),
            )),
            secret_repository.clone(),
            ios_policy.clone(),
        ),
    );
    let sprite_service = Arc::new(
        tt_application::services::sprite_service::SpriteService::new(Arc::new(
            tt_adapter_storage_userdata::FileSpriteRepository::new(
                data_directory.characters().to_path_buf(),
            ),
        )),
    );
    let database_service = Arc::new(
        tt_application::services::database_service::DatabaseService::new(Arc::new(
            tt_adapter_triviumdb::TriviumDatabaseBackend::new(
                data_root.join("_tauritavern/databases"),
            ),
        )),
    );
    let agent_profile_service = Arc::new(AgentProfileService::new(
        agent_profile_repository.clone(),
        agent_profile_repository,
        preset_repository.clone(),
        file_agent_repository.clone(),
    ));
    let agent_profile_diagnostic_service = Arc::new(AgentProfileDiagnosticService::new(
        agent_profile_service.clone(),
        preset_repository.clone(),
        llm_connection_service.clone(),
    ));
    let prompt_assembly_service = Arc::new(PromptAssemblyService::new(
        agent_profile_service.clone(),
        preset_repository,
        llm_connection_service.clone(),
    ));
    let agent_runtime_service = Arc::new(AgentRuntimeService::new(
        file_agent_repository.clone(),
        file_agent_repository.clone(),
        file_agent_repository.clone(),
        file_agent_repository.clone(),
        file_chat_repository.clone(),
        file_chat_repository.clone(),
        skill_service.clone(),
        Arc::new(ChatCompletionAgentModelGateway::new(
            chat_completion_service.clone(),
        )),
        agent_profile_service.clone(),
        llm_connection_service.clone(),
        prompt_assembly_service.clone(),
        mcp_service.clone(),
        Arc::new(tt_adapter_workspace_shell::WorkspaceShellEngine),
        Arc::new(tt_application::services::agent_extension_tools::AgentExtensionTools::default()),
        tokenization_service.clone(),
        Arc::new(tt_adapter_media::MediaToolImageNormalizer),
    ));
    let agent_run_history_service = Arc::new(AgentRunHistoryService::new(
        file_agent_repository.clone(),
        settings_repository.clone(),
        agent_runtime_service.clone() as Arc<dyn AgentRunActivity>,
        agent_runtime_service.run_lifecycle_lock(),
    ));
    let agent_run_retention_automation_service = Arc::new(AgentRunRetentionAutomationService::new(
        settings_repository.clone(),
        agent_run_history_service.clone(),
    ));
    let agent_workspace_lifecycle_service = Arc::new(AgentWorkspaceLifecycleService::new(
        file_agent_repository,
        agent_runtime_service.clone() as Arc<dyn AgentRunActivity>,
        agent_runtime_service.run_lifecycle_lock(),
    ));

    let chat_history_coordinator = Arc::new(ChatHistoryCoordinator::new(
        file_chat_repository.clone(),
        file_chat_repository.clone(),
    ));
    let chat_commit_service = Arc::new(ChatCommitService::new(
        file_chat_repository.clone(),
        chat_history_coordinator.clone(),
    ));
    let group_service = Arc::new(GroupService::new(
        Arc::new(FileGroupRepository::new(
            data_directory.groups().to_path_buf(),
            data_directory.group_chats().to_path_buf(),
        )),
        agent_workspace_lifecycle_service.clone(),
        chat_history_coordinator.clone(),
    ));
    let character_service = Arc::new(CharacterService::new(
        character_repository.clone(),
        file_chat_repository.clone(),
        world_info_repository.clone(),
        agent_workspace_lifecycle_service.clone(),
        chat_history_coordinator.clone(),
    ));
    let chat_service = Arc::new(ChatService::new(
        file_chat_repository.clone(),
        character_repository,
        agent_workspace_lifecycle_service.clone(),
        chat_history_coordinator.clone(),
    ));
    let group_chat_service = Arc::new(GroupChatService::new(
        file_chat_repository.clone(),
        agent_workspace_lifecycle_service,
        chat_history_coordinator.clone(),
    ));
    let secret_service = Arc::new(SecretService::new(
        secret_repository,
        settings.allow_keys_exposure,
    ));
    let request_proxy_runtime: Arc<dyn RequestProxyRuntime> = http_client_pool.clone();
    let settings_service = Arc::new(SettingsService::new(
        Arc::new(FileAvatarRepository::new(
            default_user_dir.join("User Avatars"),
        )),
        settings_repository,
        request_proxy_runtime,
        file_chat_repository,
        generation_runtime.clone(),
    ));

    let host_resource_service = Arc::new(HostResourceService::new(
        settings.avatar_persona_original_images_enabled,
        Arc::new(FilesystemHostResourceStore::from_data_root(&data_root)),
    ));

    let user_file_service = Arc::new(UserFileService::new(Arc::new(
        FilesystemUserFileStore::from_data_root(&data_root),
    )));
    let archive_files = Arc::new(ServerDataArchiveFiles::new(&data_root));
    let data_archive_service = Arc::new(DataArchiveService::new(
        database_service.clone(),
        Arc::new(DataArchiveJobRegistry::new()),
        tokio::runtime::Handle::current(),
        Arc::new(tt_adapter_archive::FileDataArchiveExecutor {
            prepare_user_data: prepare_imported_user_data,
            read_personas: tt_adapter_media::persona_cards::read_personas,
        }),
        archive_files.clone(),
        Arc::new(DataDirectoryInitializer),
        Arc::new(ServiceCacheReconciler {
            character_service: character_service.clone(),
            chat_service: chat_service.clone(),
            group_chat_service: group_chat_service.clone(),
            group_service: group_service.clone(),
            secret_service: secret_service.clone(),
            settings_service: settings_service.clone(),
            chat_history_coordinator: chat_history_coordinator.clone(),
            mcp_service: mcp_service.clone(),
        }),
    ));
    Ok(ServerServices {
        character_service,
        chat_service,
        chat_history_coordinator,
        group_chat_service,
        asset_service,
        user_media_service,
        provider_metadata_service,
        stable_diffusion_service,
        translate_service,
        tts_service,
        chat_commit_service,
        settings_service,
        secret_service,
        skill_service,
        content_service,
        extension_service,
        extension_store_service,
        avatar_service,
        group_service,
        background_service,
        image_metadata_service,
        theme_service,
        preset_service,
        quick_reply_service,
        agent_profile_service,
        agent_profile_diagnostic_service,
        prompt_assembly_service,
        agent_run_history_service,
        agent_run_retention_automation_service,
        agent_runtime_service,
        agent_pages: Default::default(),
        chat_completion_service,
        text_completion_service,
        horde_service,
        cors_proxy_service,
        generation_runtime,
        import_source_access_service,
        llm_connection_service,
        tokenization_service,
        world_info_service: Arc::new(WorldInfoService::new(world_info_repository)),
        host_resource_service,
        user_file_service,
        sprite_service,
        mcp_service,
        searxng_search_service,
        vector_service,
        database_service,
        user_endpoint_access_service,
        archive_files,
        llm_api_logs,
        data_archive_service,
        ios_policy,
    })
}

/// Runs on an archive's staged files: settings the server could not load never replace the target's.
fn prepare_imported_user_data(
    user_root: &Path,
    target_user_root: &Path,
) -> Result<(), DomainError> {
    validate_user_settings_blocking(user_root)?;
    tt_adapter_media::persona_cards::migrate_personas(user_root, target_user_root)
}
