use serde::{Deserialize, Serialize};

use crate::dto::character_dto::CharacterDto;
use crate::dto::group_dto::GroupDto;
use crate::dto::secret_dto::SecretStateDto;
use tt_domain::ios_policy::IosPolicyActivationReport;
use tt_domain::models::text_completion_type::TextCompletionType;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BootstrapMetadataDto {
    pub characters: Vec<CharacterDto>,
    pub groups: Vec<GroupDto>,
    pub avatars: Vec<String>,
    pub secret_state: SecretStateDto,
    pub ios_policy: IosPolicyActivationReport,
    pub available_chat_completion_sources: Vec<String>,
    pub available_text_completion_types: Vec<String>,
}

impl BootstrapMetadataDto {
    pub fn new(
        ios_policy: &IosPolicyActivationReport,
        characters: Vec<CharacterDto>,
        groups: Vec<GroupDto>,
        avatars: Vec<String>,
        secret_state: SecretStateDto,
    ) -> Self {
        Self {
            available_chat_completion_sources: ios_policy
                .capabilities
                .llm
                .available_chat_completion_sources()
                .map(|source| source.key().to_string())
                .collect(),
            available_text_completion_types: TextCompletionType::ALL
                .iter()
                .map(|api_type| api_type.key().to_string())
                .collect(),
            ios_policy: ios_policy.clone(),
            characters,
            groups,
            avatars,
            secret_state,
        }
    }
}
