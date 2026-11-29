//! Import-source consent over HTTP.
//!
//! The Tauri host asks with a native dialog before a download's first request
//! and before each redirect. The server cannot open a dialog, so an ungranted
//! origin fails the request with `import_source_authorization_required`; the
//! page confirms, calls `grant_import_source`, and retries once
//! (`src/tauri/main/bootstrap/server-endpoint-consent.js`).

use std::sync::Mutex;

use async_trait::async_trait;
use tt_application::errors::ApplicationError;
use tt_application::services::external_import_service::ImportSourceAccessService;
use tt_application::services::user_grants::UserGrants;
use tt_domain::errors::DomainError;
use tt_domain::models::endpoint_url::http_origin;
use tt_ports::external_import::DownloadSources;
use url::Url;

use crate::error::ServerError;

pub struct ServerImportSources<'a> {
    access: &'a ImportSourceAccessService,
    denied: Mutex<Option<String>>,
}

impl<'a> ServerImportSources<'a> {
    pub fn new(access: &'a ImportSourceAccessService) -> Self {
        Self {
            access,
            denied: Mutex::new(None),
        }
    }

    /// An error caused by an ungranted source becomes the consent request.
    pub fn map_error(&self, error: impl Into<ServerError>) -> ServerError {
        match self.denied.lock().expect("import source lock").take() {
            Some(origin) => ServerError::ImportSourceAuthorizationRequired(origin),
            None => error.into(),
        }
    }

    pub fn finish<T>(&self, result: Result<T, ApplicationError>) -> Result<T, ServerError> {
        result.map_err(|error| self.map_error(error))
    }
}

#[async_trait]
impl DownloadSources for ServerImportSources<'_> {
    async fn allow(&self, url: &Url) -> Result<(), DomainError> {
        let origin = http_origin(url)?;
        if self.access.is_allowed(&origin).await {
            return Ok(());
        }
        *self.denied.lock().expect("import source lock") = Some(origin);
        Err(DomainError::Cancelled(
            "Import source authorization required".into(),
        ))
    }
}

/// Grants an origin the page confirmed with the user.
pub async fn grant(access: &ImportSourceAccessService, source: &str) -> Result<(), ServerError> {
    if source.len() > 8192 {
        return Err(ServerError::BadRequest("Invalid import source".into()));
    }
    let url =
        Url::parse(source).map_err(|_| ServerError::BadRequest("Invalid import source".into()))?;
    access.grant(&http_origin(&url)?).await;
    Ok(())
}
