//! JSON-only services; channel-bound native commands are deliberately absent.
use crate::rpc::{arg, ok, opt_arg, staged, staged_skill_input};
use crate::{error::ServerError, state::SharedState};
use serde_json::Value;
use tt_application::dto::{agent_dto::*, mcp_dto::*};
use tt_application::services::user_grants::UserGrants;

pub async fn dispatch(
    state: &SharedState,
    owner: &str,
    command: &str,
    args: Value,
) -> Option<Result<Value, ServerError>> {
    match run(state, owner, command, args).await {
        Ok(Some(value)) => Some(Ok(value)),
        Ok(None) => None,
        Err(error) => Some(Err(error)),
    }
}
async fn run(
    state: &SharedState,
    owner: &str,
    command: &str,
    args: Value,
) -> Result<Option<Value>, ServerError> {
    let s = &state.services;
    let runtime = || s.agent_pages.runtime(owner, &s.agent_runtime_service);
    let owned_runtime = || async {
        let runtime = runtime()?;
        let run_id = args["dto"]["runId"]
            .as_str()
            .ok_or_else(|| ServerError::BadRequest("Missing runId".into()))?;
        if !runtime.owns_run(run_id).await {
            return Err(ServerError::NotFound(
                "No active run owned by this page".into(),
            ));
        }
        Ok(runtime)
    };
    let value=match command {
        "read_frontend_template"=>ok(state.templates().read_frontend_template(&arg::<String>(&args,"name")?)?),
        "read_frontend_extension_template"=>ok(state.templates().read_frontend_extension_template(&arg::<String>(&args,"extension")?,&arg::<String>(&args,"name")?)?),
        "grant_user_endpoint"=>{
            if !arg::<bool>(&args,"confirmed")? {return Err(ServerError::BadRequest("Endpoint trust must be confirmed".into()));}
            let endpoint:String=arg(&args,"endpoint")?;
            if endpoint.len()>8192 {return Err(ServerError::BadRequest("Invalid endpoint".into()));}
            let url=url::Url::parse(&endpoint).map_err(|_|ServerError::BadRequest("Invalid endpoint".into()))?;
            let origin=tt_domain::models::endpoint_url::http_origin(&url)?;
            s.user_endpoint_access_service.grant(&origin).await;ok(())
        },
        "database_handle"=>ok(s.database_service.execute(arg(&args,"request")?).await?),
        "vector_handle"=>{let path:String=arg(&args,"path")?;let request=arg(&args,"request")?;ensure_endpoint(state,s.vector_service.resolve_user_endpoint(&path,&request)?.as_ref()).await?;ok(s.vector_service.handle_request(&path,request).await?)},
        "search_searxng"=>{let request=s.searxng_search_service.prepare_request(arg(&args,"dto")?)?;ensure_endpoint(state,Some(&request.base_url)).await?;ok(s.searxng_search_service.search(request).await?)},
        "get_personas"=>ok(s.avatar_service.get_personas().await?),
        "list_sprites"=>ok(s.sprite_service.list(arg(&args,"dto")?).await?),
        "delete_sprite"=>ok(s.sprite_service.delete(arg(&args,"dto")?).await?),
        "upload_sprite"=>{let dto:tt_application::dto::sprite_dto::UploadSpriteDto=arg(&args,"dto")?;staged(state,&dto.file_path)?;ok(s.sprite_service.upload(dto).await?)},
        "upload_sprite_pack"=>{let dto:tt_application::dto::sprite_dto::UploadSpritePackDto=arg(&args,"dto")?;staged(state,&dto.file_path)?;ok(s.sprite_service.upload_pack(dto).await?)},
        "list_chat_backup_catalog"=>ok(s.chat_service.list_chat_backup_catalog().await?),
        "get_character_chat_integrity"=>ok(s.chat_service.get_character_chat_integrity(&arg::<String>(&args,"characterName")?,&arg::<String>(&args,"fileName")?).await?),
        "discover_skill_imports"=>{let input=arg(&args,"input")?;staged_skill_input(state,&input)?;ok(s.skill_service.discover_imports(input).await?)},
        "discard_skill_import_archive"=>{let path=arg::<String>(&args,"path")?;staged(state,&path)?;ok(s.skill_service.discard_import_archive(&path).await?)},
        "grant_import_source"=>{
            if !arg::<bool>(&args,"confirmed")? {return Err(ServerError::BadRequest("Import source trust must be confirmed".into()));}
            crate::import_sources::grant(&s.import_source_access_service,&arg::<String>(&args,"source")?).await?;ok(())
        }
        "stage_content_from_url"=>{
            let sources=crate::import_sources::ServerImportSources::new(&s.import_source_access_service);
            let upload=state.upload_staging.begin("content","bin",0).await?;
            let download=std::path::PathBuf::from(&upload.file_path);
            let staged=async {
                let content=sources.finish(s.content_service.download_content(&arg::<String>(&args,"url")?,&download,&sources).await)?;
                let path=state.upload_staging.adopt_renamed(&download,content.extension).await?;
                Ok::<_,ServerError>(serde_json::json!({"path":path,"name":content.name,"kind":content.kind}))
            }.await;
            match staged {
                Ok(value)=>ok(value),
                Err(error)=>{let _=state.upload_staging.discard(&upload.file_path).await;return Err(error);}
            }
        }
        "read_agent_run_checkpoint"=>ok(s.agent_runtime_service.read_run_checkpoint(arg(&args,"dto")?).await?),
        "read_agent_task_detail"=>ok(s.agent_runtime_service.read_task_detail(arg(&args,"dto")?).await?),
        "load_agent_session_profile"=>ok(s.agent_runtime_service.load_session_profile().await?),
        "create_agent_session"=>ok(s.agent_runtime_service.create_session().await?),
        "list_agent_sessions"=>ok(runtime()?.list_sessions().await?),
        "rename_agent_session"=>ok(s.agent_runtime_service.rename_session(arg(&args,"dto")?).await?),
        "delete_agent_session"=>ok(s.agent_runtime_service.delete_session(arg(&args,"dto")?).await?),
        "read_agent_session"=>ok(s.agent_runtime_service.read_session(arg(&args,"dto")?).await?),
        "copy_agent_chat_persistent_states"=>{
            let dto:AgentCopyChatPersistentStatesDto=arg(&args,"dto")?;
            use tt_application::services::agent_workspace_lifecycle_service::AgentChatWorkspaceTarget;
            ok(s.chat_service.copy_agent_persistent_states(&AgentChatWorkspaceTarget{chat_ref:dto.source_chat_ref,stable_chat_id:dto.source_stable_chat_id},&AgentChatWorkspaceTarget{chat_ref:dto.target_chat_ref,stable_chat_id:dto.target_stable_chat_id}).await?)
        }
        "get_chat_completions_status"=>{let dto=arg(&args,"dto")?;ensure_endpoint(state,s.chat_completion_service.resolve_status_user_endpoint(&dto)?.as_ref()).await?;ok(s.chat_completion_service.get_status(dto).await?)},
        "generate_chat_completion"=>{let dto=arg(&args,"dto")?;ensure_endpoint(state,s.chat_completion_service.resolve_generate_user_endpoint(&dto)?.as_ref()).await?;let id=stream_id(&args,"requestId")?;ok(s.chat_completion_service.generate_request(s.generation_runtime.register_request(&id)?,dto).await?)},
        "start_chat_completion_stream"=>{let dto=arg(&args,"dto")?;ensure_endpoint(state,s.chat_completion_service.resolve_generate_user_endpoint(&dto)?.as_ref()).await?;ok(s.chat_completion_service.start_stream(stream_id(&args,"streamId")?,dto).await?)},
        "read_generation_stream"=>ok(s.generation_runtime.read_stream(&stream_id(&args,"streamId")?,arg(&args,"afterSeq")?).await?),
        "close_generation_stream"=>{s.generation_runtime.close_stream(&stream_id(&args,"streamId")?).await;ok(())},
        "cancel_generation"=>{s.generation_runtime.cancel_request(&stream_id(&args,"requestId")?);ok(())},
        "get_generation_notification_state"=>ok(serde_json::json!({"enabled":s.generation_runtime.notifications_enabled(),"backgroundShowsProgressUi":s.generation_runtime.background_shows_progress_ui()})),
        "preview_chat_completion_request"=>{
            let request=s.chat_completion_service.preview_request(arg(&args,"dto")?).await?;
            ok(tt_adapter_provider_http::llm_exchange_view::preview_chat_completion_request(
                request.source,&request.base_url,&request.endpoint_path,&request.payload,&request.body,request.http,
            ))
        }
        // ---- text completion: mirrors `text_completion_commands.rs` ----
        "get_text_completions_status"=>{let t=&s.text_completion_service;let server=t.prepare_status(arg(&args,"dto")?)?;ensure_endpoint(state,server.user_endpoint()).await?;ok(t.get_status(server).await?)},
        "get_text_completions_props"=>{let t=&s.text_completion_service;let prepared=t.prepare_props(arg(&args,"dto")?)?;ensure_endpoint(state,prepared.user_endpoint()).await?;ok(t.get_props(prepared).await?)},
        "generate_text_completion"=>{
            let id=stream_id(&args,"requestId")?;
            let request=s.generation_runtime.register_request(&id)?;
            let t=&s.text_completion_service;let prepared=t.prepare_generation(arg(&args,"dto")?)?;
            ensure_endpoint(state,prepared.user_endpoint()).await?;
            ok(t.generate_request(request,prepared).await?)
        }
        "start_text_completion_stream"=>{let t=&s.text_completion_service;let prepared=t.prepare_generation(arg(&args,"dto")?)?;ensure_endpoint(state,prepared.user_endpoint()).await?;ok(t.start_stream(stream_id(&args,"streamId")?,prepared).await?)},
        "encode_text_completion_tokens"=>{let t=&s.text_completion_service;let prepared=t.prepare_encode(arg(&args,"dto")?)?;ensure_endpoint(state,prepared.user_endpoint()).await?;ok(t.encode(prepared).await?)},
        "download_ollama_model"=>{let t=&s.text_completion_service;let prepared=t.prepare_ollama_download(arg(&args,"dto")?)?;ensure_endpoint(state,prepared.user_endpoint()).await?;ok(t.download(prepared).await?)},
        "download_tabby_model"=>{let t=&s.text_completion_service;let prepared=t.prepare_tabby_download(arg(&args,"dto")?)?;ensure_endpoint(state,prepared.user_endpoint()).await?;ok(t.download(prepared).await?)},
        // ---- AI Horde: mirrors `horde_commands.rs` ----
        "check_horde_status"=>ok(s.horde_service.check_status().await?),
        "get_horde_text_workers"=>ok(s.horde_service.text_workers(arg(&args,"force")?).await?),
        "get_horde_text_models"=>ok(s.horde_service.text_models(arg(&args,"force")?).await?),
        "get_horde_user_info"=>ok(s.horde_service.user_info().await?),
        "start_horde_text_stream"=>ok(s.horde_service.start_text_stream(stream_id(&args,"streamId")?,arg(&args,"dto")?).await?),
        "count_text_tokens"=>ok(s.tokenization_service.count_text_tokens(arg(&args,"dto")?).await?),
        "count_text_tokens_batch"=>ok(s.tokenization_service.count_text_tokens_batch(arg(&args,"dto")?).await?),
        "get_openrouter_providers"=>ok(s.provider_metadata_service.openrouter_providers().await?),
        "exchange_openrouter_code"=>ok(s.provider_metadata_service.exchange_openrouter_code(arg(&args,"dto")?).await?),
        "devlog_get_llm_api_log_view"=>{
            let id:u64=arg(&args,"id")?;
            match s.llm_api_logs.view(id) {Some(view)=>ok(view),None=>return Err(ServerError::NotFound(format!("LLM API log {id} is no longer kept")))}
        }
        "list_mcp_servers"=>ok(s.mcp_service.list_servers().await?),
        "create_mcp_server"=>{let dto:CreateMcpServerDto=arg(&args,"dto")?;ok(s.mcp_service.create_server(dto.display_name,dto.endpoint,dto.headers,dto.protocol_version).await?)},
        "update_mcp_server"=>{let dto:UpdateMcpServerDto=arg(&args,"dto")?;ok(s.mcp_service.update_server(&dto.registration_id,dto.display_name,dto.endpoint,dto.headers,dto.protocol_version).await?)},
        "set_mcp_server_state"=>{let dto:SetMcpServerStateDto=arg(&args,"dto")?;ok(s.mcp_service.set_server_state(&dto.registration_id,dto.state).await?)},
        "remove_mcp_server"=>{let dto:McpRegistrationIdDto=arg(&args,"dto")?;ok(s.mcp_service.remove_server(&dto.registration_id).await?)},
        "discover_mcp_tools"=>{let dto:McpRegistrationIdDto=arg(&args,"dto")?;ensure_endpoint(state,s.mcp_service.resolve_user_endpoint(&dto.registration_id).await.as_ref()).await?;ok(s.mcp_service.discover_tools(&dto.registration_id).await?)},
        "refresh_mcp_tools"=>{let dto:McpRegistrationIdDto=arg(&args,"dto")?;ensure_endpoint(state,s.mcp_service.resolve_user_endpoint(&dto.registration_id).await.as_ref()).await?;ok(s.mcp_service.refresh_tools(&dto.registration_id).await?)},
        "set_mcp_tool_permission"=>{let dto:SetMcpToolPermissionDto=arg(&args,"dto")?;ok(s.mcp_service.set_tool_permission(&dto.registration_id,dto.native_name,dto.permission).await?)},
        "set_mcp_tool_description_override"=>{let dto:SetMcpToolDescriptionOverrideDto=arg(&args,"dto")?;ok(s.mcp_service.set_tool_description_override(&dto.registration_id,dto.native_name,dto.override_).await?)},
        "start_mcp_test_call"=>{let dto:McpTestCallIdDto=arg(&args,"dto")?;ok(s.mcp_service.start_call(&dto.call_id).await?)},
        "test_mcp_tool_call"=>{let dto:TestMcpToolCallDto=arg(&args,"dto")?;ensure_endpoint(state,s.mcp_service.resolve_user_endpoint(&dto.registration_id).await.as_ref()).await?;ok(s.mcp_service.test_call(&dto.call_id,&dto.registration_id,dto.native_name,dto.arguments_json).await?)},
        "cancel_mcp_test_call"=>{let dto:McpTestCallIdDto=arg(&args,"dto")?;ok(s.mcp_service.cancel_call(&dto.call_id).await?)},
        "list_legacy_mcp_tools"=>ok(s.mcp_service.list_legacy_tools_cached().await?),
        "start_legacy_mcp_tool_call"=>{let dto:McpExecutionCallIdDto=arg(&args,"dto")?;ok(s.mcp_service.start_call(&dto.execution_call_id).await?)},
        "call_legacy_mcp_tool"=>{let dto:CallLegacyMcpToolDto=arg(&args,"dto")?;ensure_endpoint(state,s.mcp_service.resolve_tool_user_endpoint(&dto.tool_id).await.as_ref()).await?;ok(s.mcp_service.call_legacy_tool(&dto.execution_call_id,&dto.tool_id,dto.arguments_json).await?)},
        "cancel_legacy_mcp_tool_call"=>{let dto:McpExecutionCallIdDto=arg(&args,"dto")?;ok(s.mcp_service.cancel_call(&dto.execution_call_id).await?)},
        "start_agent_run" => ok(runtime()?.start_run(arg(&args, "dto")?).await?),
        "prepare_agent_prompt_assembly" => {
            let dto: AgentPreparePromptAssemblyDto = arg(&args, "dto")?;
            let services = &state.services;
            let profile = services
                .prompt_assembly_service
                .resolve_profile(
                    dto.profile_id.as_deref(),
                    services.agent_runtime_service.tool_catalog(),
                )
                .await?;
            let visible_tools = runtime()?.visible_model_tools(&profile).await?;
            ok(services
                .prompt_assembly_service
                .prepare_frontend_prompt_assembly(
                    dto,
                    profile,
                    &visible_tools,
                    tt_domain::models::agent::AgentInvocationExitPolicy::RunFinishAllowed,
                )
                .await?)
        }
        "list_agent_tools" => ok(runtime()?
            .tool_catalog_items(
                opt_arg::<AgentListToolsDto>(&args, "dto")?
                    .unwrap_or_default()
                    .context,
            )
            .await?),
        "resolve_agent_system_prompt" => {
            let dto: AgentResolveSystemPromptDto = arg(&args, "dto")?;
            ok(AgentResolveSystemPromptResultDto {
                agent_system_prompt: runtime()?
                    .resolve_agent_system_prompt(dto.profile_id.as_deref())
                    .await?,
            })
        }
        "save_agent_profile" => {
            let dto: AgentSaveProfileDto = arg(&args, "dto")?;
            ok(runtime()?.save_profile(dto.profile).await?)
        }
        "read_agent_prompt_assembly_request" => ok(owned_runtime()
            .await?
            .read_prompt_assembly_request(arg(&args, "dto")?)
            .await?),
        "resolve_agent_chat_commit" => ok(owned_runtime()
            .await?
            .resolve_chat_commit(arg(&args, "dto")?)
            .await?),
        "resolve_agent_prompt_assembly" => ok(owned_runtime()
            .await?
            .resolve_prompt_assembly(arg(&args, "dto")?)
            .await?),
        "resolve_agent_persistent_state_metadata_update" => ok(owned_runtime()
            .await?
            .resolve_persistent_state_metadata_update(arg(&args, "dto")?)
            .await?),
        "resume_agent_run" => ok(runtime()?.resume_run(arg(&args, "dto")?).await?),
        "finish_agent_run_presentation" => ok(owned_runtime()
            .await?
            .finish_run_presentation(arg(&args, "dto")?)
            .await?),
        "list_active_agent_runs" => ok(runtime()?.list_active_runs().await),
        "save_agent_session_profile" => {
            ok(runtime()?.save_session_profile(arg(&args, "dto")?).await?)
        }
        "prepare_agent_session_run" => {
            ok(runtime()?.prepare_session_run(arg(&args, "dto")?).await?)
        }
        "start_agent_session_run" => ok(runtime()?.start_session_run(arg(&args, "dto")?).await?),
        "register_agent_extension_tool" => {
            ok(s.agent_pages.register(owner, arg(&args, "definition")?)?)
        }
        "set_agent_extension_tool_enabled" => {
            let dto: tt_contracts::extension_tools::SetExtensionToolEnabledDto = arg(&args, "dto")?;
            ok(s.agent_pages
                .tools(owner)?
                .set_enabled(owner, &dto.tool_id, dto.enabled)?)
        }
        "resolve_agent_extension_tool_call" => {
            let dto: tt_contracts::extension_tools::ResolveExtensionToolCallDto =
                arg(&args, "dto")?;
            ok(s.agent_pages
                .tools(owner)?
                .resolve(owner, &dto.request_id, dto.result))
        }
        _=>return Ok(None),
    }?;
    Ok(Some(value))
}
fn stream_id(args: &Value, key: &str) -> Result<String, ServerError> {
    let id: String = arg(args, key)?;
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    {
        return Err(ServerError::BadRequest("Invalid completion id".into()));
    }
    Ok(id)
}

/// `None` is a built-in destination; user-configured ones need a browser-confirmed origin grant.
pub(crate) async fn ensure_endpoint(
    state: &SharedState,
    endpoint: Option<&url::Url>,
) -> Result<(), ServerError> {
    use tt_application::services::user_grants::UserGrants;
    if let Some(endpoint) = endpoint {
        let origin = tt_domain::models::endpoint_url::http_origin(endpoint)?;
        if !state
            .services
            .user_endpoint_access_service
            .is_allowed(&origin)
            .await
        {
            return Err(ServerError::EndpointAuthorizationRequired(origin));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn frontend_template_commands_load_html_and_reject_path_escape() {
        let root = std::env::temp_dir().join(format!("tt-template-rpc-{}", rand::random::<u64>()));
        let frontend = root.join("frontend");
        tokio::fs::create_dir_all(frontend.join("scripts/templates"))
            .await
            .unwrap();
        tokio::fs::create_dir_all(frontend.join("scripts/extensions/regex"))
            .await
            .unwrap();
        tokio::fs::write(
            frontend.join("scripts/templates/help.html"),
            "<section>Help</section>",
        )
        .await
        .unwrap();
        tokio::fs::write(
            frontend.join("scripts/extensions/regex/dropdown.html"),
            "<button>Regex</button>",
        )
        .await
        .unwrap();
        let services = crate::composition::build(
            &root,
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.."),
            Default::default(),
            crate::product::USER_AGENT,
        )
        .await
        .unwrap();
        let state = std::sync::Arc::new(crate::state::AppState {
            services,
            auth: crate::auth::Auth::new(None),
            frontend_dir: frontend.clone(),
            csrf_token: "test".into(),
            upload_staging: std::sync::Arc::new(crate::upload::UploadStaging::new(&root)),
            browser_resources: Default::default(),
            templates: Default::default(),
        });
        assert_eq!(
            dispatch(
                &state,
                "open:test",
                "read_frontend_template",
                serde_json::json!({"name":"help.html"})
            )
            .await
            .unwrap()
            .unwrap(),
            "<section>Help</section>"
        );
        assert_eq!(
            dispatch(
                &state,
                "open:test",
                "read_frontend_extension_template",
                serde_json::json!({"extension":"regex","name":"dropdown"})
            )
            .await
            .unwrap()
            .unwrap(),
            "<button>Regex</button>"
        );
        for name in ["../outside.html", "/etc/passwd", "..\\outside.html", ""] {
            assert!(matches!(
                dispatch(
                    &state,
                    "open:test",
                    "read_frontend_template",
                    serde_json::json!({"name":name})
                )
                .await,
                Some(Err(ServerError::BadRequest(_)))
            ));
        }
        assert!(matches!(
            dispatch(
                &state,
                "open:test",
                "read_frontend_extension_template",
                serde_json::json!({"extension":"../regex","name":"dropdown"})
            )
            .await,
            Some(Err(ServerError::BadRequest(_)))
        ));
        #[cfg(unix)]
        {
            tokio::fs::write(root.join("outside.html"), "private")
                .await
                .unwrap();
            std::os::unix::fs::symlink(
                root.join("outside.html"),
                frontend.join("scripts/templates/escape.html"),
            )
            .unwrap();
            assert!(
                dispatch(
                    &state,
                    "open:test",
                    "read_frontend_template",
                    serde_json::json!({"name":"escape.html"})
                )
                .await
                .unwrap()
                .is_err()
            );
        }
        drop(state);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }
}
