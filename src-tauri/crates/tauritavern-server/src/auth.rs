//! Single-user password gate.
//!
//! Scope is deliberately small: one shared password, one opaque session cookie,
//! sessions held in memory. This is not a user-account system; it exists so the
//! port is not open to anyone who can reach it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use rand::Rng;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::browser_resources::RequestOwner;
use crate::error::ServerError;

pub const SESSION_COOKIE: &str = "tt_session";
const SESSION_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const MAX_REVOKED_DOCUMENTS: usize = 1024;

pub struct Auth {
    password_hash: Option<[u8; 32]>,
    sessions: Mutex<HashMap<String, Instant>>,
    streams: Mutex<StreamGrants>,
}

#[derive(Default)]
struct StreamGrants {
    live: HashMap<String, Weak<CancellationToken>>,
    // Without a session cookie, an in-flight hello can present its document ID after logout.
    revoked_documents: HashMap<String, Instant>,
}

pub struct StreamGrant {
    revoked: Arc<CancellationToken>,
    expires: Option<Instant>,
}

impl StreamGrant {
    pub async fn revoked(self) {
        if let Some(expires) = self.expires {
            tokio::select! {
                _ = tokio::time::sleep_until(expires) => {},
                _ = self.revoked.cancelled() => {},
            }
        } else {
            self.revoked.cancelled().await;
        }
    }
}

impl Auth {
    pub fn new(password: Option<String>) -> Self {
        Self {
            password_hash: password.map(|value| hash(value.as_bytes())),
            sessions: Mutex::new(HashMap::new()),
            streams: Mutex::default(),
        }
    }

    /// True when no password was configured, so every request is already allowed.
    pub fn is_open(&self) -> bool {
        self.password_hash.is_none()
    }

    /// Verifies a password in constant time and issues a session token.
    pub fn login(&self, password: &str) -> Option<String> {
        let expected = self.password_hash?;
        let candidate = hash(password.as_bytes());
        if !bool::from(candidate.ct_eq(&expected)) {
            return None;
        }

        let mut bytes = [0u8; 32];
        rand::rng().fill_bytes(&mut bytes);
        let token = hex::encode(bytes);

        let mut sessions = self.sessions.lock().expect("session lock");
        sessions.retain(|_, issued| issued.elapsed() < SESSION_TTL);
        sessions.insert(token.clone(), Instant::now());
        Some(token)
    }

    pub fn is_valid_session(&self, token: &str) -> bool {
        self.is_open() || self.session_expiry(token).is_some()
    }

    fn session_expiry(&self, token: &str) -> Option<Instant> {
        let mut sessions = self.sessions.lock().expect("session lock");
        match sessions.get(token) {
            Some(issued) if issued.elapsed() < SESSION_TTL => Some(*issued + SESSION_TTL),
            Some(_) => {
                sessions.remove(token);
                None
            }
            None => None,
        }
    }

    fn grant_key<'a>(&self, owner: &'a RequestOwner) -> &'a str {
        if self.is_open() {
            &owner.0
        } else {
            owner.session()
        }
    }

    pub fn stream_grant(&self, owner: &RequestOwner) -> Option<StreamGrant> {
        let mut streams = self.streams.lock().expect("stream grant lock");
        let expires = if self.is_open() {
            if streams
                .revoked_documents
                .get(&owner.0)
                .is_some_and(|until| *until > Instant::now())
            {
                return None;
            }
            None
        } else {
            Some(self.session_expiry(owner.session())?)
        };
        let key = self.grant_key(owner);
        let revoked = streams
            .live
            .get(key)
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| {
                streams.live.retain(|_, grant| grant.strong_count() != 0);
                let grant = Arc::new(CancellationToken::new());
                streams.live.insert(key.to_owned(), Arc::downgrade(&grant));
                grant
            });
        Some(StreamGrant { revoked, expires })
    }

    pub fn logout(&self, owner: &RequestOwner) -> Result<(), ServerError> {
        let mut streams = self.streams.lock().expect("stream grant lock");
        if self.is_open() {
            let now = Instant::now();
            streams.revoked_documents.retain(|_, until| *until > now);
            // Never forget an unexpired revocation to make room for a new one.
            if streams.revoked_documents.len() == MAX_REVOKED_DOCUMENTS
                && !streams.revoked_documents.contains_key(&owner.0)
            {
                return Err(ServerError::TooManyRequests(
                    "Too many recently logged-out documents".into(),
                ));
            }
            streams
                .revoked_documents
                .insert(owner.0.clone(), now + SESSION_TTL);
        } else {
            self.sessions
                .lock()
                .expect("session lock")
                .remove(owner.session());
        }
        if let Some(grant) = streams
            .live
            .remove(self.grant_key(owner))
            .and_then(|weak| weak.upgrade())
        {
            grant.cancel();
        }
        Ok(())
    }
}

fn hash(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

/// Extracts the session token from a `Cookie` header value.
pub fn session_token_from_cookies(header: &str) -> Option<&str> {
    header.split(';').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        (name.trim() == SESSION_COOKIE).then(|| value.trim())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrong_password_yields_no_session() {
        let auth = Auth::new(Some("hunter2".into()));
        assert!(auth.login("nope").is_none());
        assert!(!auth.is_valid_session("anything"));
    }

    #[test]
    fn correct_password_yields_a_usable_session() {
        let auth = Auth::new(Some("hunter2".into()));
        let token = auth.login("hunter2").expect("login");
        assert!(auth.is_valid_session(&token));
        auth.logout(&RequestOwner::new(&token, "tab").unwrap())
            .unwrap();
        assert!(!auth.is_valid_session(&token));
    }

    #[test]
    fn open_mode_accepts_any_request() {
        let auth = Auth::new(None);
        assert!(auth.is_open());
        assert!(auth.is_valid_session(""));
    }

    #[tokio::test(start_paused = true)]
    async fn full_document_revocation_table_keeps_promises_until_expiry() {
        let auth = Auth::new(None);
        let owner = RequestOwner::new("open", "first").unwrap();
        auth.logout(&owner).unwrap();
        for i in 1..MAX_REVOKED_DOCUMENTS {
            auth.logout(&RequestOwner::new("open", &i.to_string()).unwrap())
                .unwrap();
        }
        auth.logout(&owner).unwrap();
        let other = RequestOwner::new("open", "other").unwrap();
        assert!(matches!(
            auth.logout(&other),
            Err(ServerError::TooManyRequests(_))
        ));
        assert!(auth.stream_grant(&owner).is_none());
        assert!(auth.stream_grant(&other).is_some());
        tokio::time::advance(SESSION_TTL).await;
        assert!(auth.stream_grant(&owner).is_some());
        auth.logout(&other).unwrap();
    }

    #[test]
    fn cookie_parsing_picks_the_session_entry() {
        assert_eq!(
            session_token_from_cookies("theme=dark; tt_session=abc123; other=1"),
            Some("abc123")
        );
        assert_eq!(session_token_from_cookies("theme=dark"), None);
    }
}
