/*
 * ShinyProxy
 *
 * Copyright (C) 2016-2026 Open Analytics
 *
 * ===========================================================================
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the Apache License as published by
 * The Apache Software Foundation, either version 2 of the License, or
 * (at your option) any later version.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY; without even the implied warranty of
 * MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 * Apache License for more details.
 *
 * You should have received a copy of the Apache License
 * along with this program.  If not, see <http://www.apache.org/licenses/>
 */

//! User sessions.
//!
//! A session is created for every request (as in the Java implementation, which uses
//! `SessionCreationPolicy.ALWAYS` so that the `none` authentication backend can keep per-browser
//! state). The cookie is named `JSESSIONID` for in-memory sessions and `SESSION` when sessions are
//! stored in Redis, matching the Java behaviour.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use tower_sessions::session::{Id, Record};
use tower_sessions::Session;

use crate::auth::AuthenticatedUser;

/// Cookie name used with in-memory sessions (Undertow's default in the Java implementation).
pub const COOKIE_MEMORY: &str = "JSESSIONID";
/// Cookie name used when sessions are stored in Redis (Spring Session's default).
pub const COOKIE_REDIS: &str = "SESSION";
/// Key under which ShinyProxy stores its session data.
const SESSION_KEY: &str = "shinyproxy";

/// Everything ShinyProxy keeps in a session.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionData {
    /// The authenticated user, when the user has logged in.
    pub user: Option<AuthenticatedUser>,
    /// CSRF token of the login form.
    pub csrf_token: Option<String>,
    /// Page to redirect to after authentication (`AUTH_SUCCESS_URL_SESSION_ATTR` in Java).
    pub auth_success_url: Option<String>,
    /// Whether the user pressed "sign out" (Java: `SP_USER_INITIATED_LOGOUT`), which decides whether a
    /// destroyed session counts as a logout or as an expiry.
    pub user_initiated_logout: bool,
    /// The state of an OpenID Connect authorization request that is in flight.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oidc_request: Option<OidcRequest>,
    /// The tokens the OpenID Connect provider issued for this session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oidc_tokens: Option<OidcTokens>,
}

/// The values of an OpenID Connect authorization request that has not come back yet.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OidcRequest {
    /// The `state` parameter, which the provider echoes.
    pub state: String,
    /// The `nonce` the id token must contain.
    pub nonce: String,
    /// The PKCE verifier, when PKCE is used.
    pub verifier: Option<String>,
    /// The redirect URI that was sent, which the token request must repeat.
    pub redirect_uri: String,
}

/// The tokens of an authenticated OpenID Connect session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OidcTokens {
    /// The access token, which apps receive in `SHINYPROXY_OIDC_ACCESS_TOKEN`.
    pub access_token: Option<String>,
    /// The refresh token.
    pub refresh_token: Option<String>,
    /// When the access token expires (epoch millis).
    pub expires_at: Option<i64>,
}

impl SessionData {
    /// Reads the session data (an empty value when the session is new).
    pub async fn load(session: &Session) -> SessionData {
        match session.get::<SessionData>(SESSION_KEY).await {
            Ok(Some(data)) => data,
            Ok(None) => SessionData::default(),
            Err(error) => {
                tracing::warn!("cannot read session data, starting a new session: {error}");
                SessionData::default()
            }
        }
    }

    /// Stores the session data.
    pub async fn store(&self, session: &Session) {
        if let Err(error) = session.insert(SESSION_KEY, self.clone()).await {
            tracing::warn!("cannot store session data: {error}");
        }
    }

    /// The CSRF token, creating one when the session does not have one yet.
    pub async fn csrf_token(&mut self, session: &Session) -> String {
        if let Some(token) = &self.csrf_token {
            return token.clone();
        }
        let token = generate_token();
        self.csrf_token = Some(token.clone());
        self.store(session).await;
        token
    }

    /// Whether the given token matches the token of this session.
    pub fn csrf_token_matches(&self, candidate: &str) -> bool {
        match &self.csrf_token {
            Some(token) => !token.is_empty() && token == candidate,
            None => false,
        }
    }
}

/// Session id of the current session, used for anonymous user names and heartbeat bookkeeping.
pub fn session_id(session: &Session) -> String {
    session
        .id()
        .map(|id| id.to_string())
        .unwrap_or_else(|| "unknown-session".to_string())
}

/// Generates a random token (CSRF tokens and anonymous ids).
pub fn generate_token() -> String {
    use rand::Rng;
    let bytes: [u8; 24] = rand::rng().random();
    hex::encode(bytes)
}

/// Cookie name for the configured session store.
pub fn cookie_name(redis_sessions: bool) -> &'static str {
    if redis_sessions {
        COOKIE_REDIS
    } else {
        COOKIE_MEMORY
    }
}

/// `SameSite` policy from the configuration value of `proxy.same-site-cookie`.
pub fn same_site(value: &str) -> tower_sessions::cookie::SameSite {
    match value.to_ascii_lowercase().as_str() {
        "strict" => tower_sessions::cookie::SameSite::Strict,
        "none" => tower_sessions::cookie::SameSite::None,
        _ => tower_sessions::cookie::SameSite::Lax,
    }
}

/// In-memory sessions that are removed once they expired, and that cannot fill the memory.
///
/// `tower_sessions::MemoryStore` only *hides* an expired session; it never removes it. This store removes the
/// expired sessions at most every [`MemorySessionStore::PURGE_INTERVAL`], when sessions are created.
///
/// That alone is not enough on the internet: a session is stored for every request without a cookie, so a
/// script that ignores cookies creates tens of thousands per second, long before any of them expires. When
/// the store is full, the sessions nobody came back to are removed first (the ones of such a script), then the
/// ones that were not used for the longest time.
#[derive(Debug, Clone)]
pub struct MemorySessionStore {
    sessions: Arc<Mutex<HashMap<Id, StoredSession>>>,
    last_purge: Arc<Mutex<Option<Instant>>>,
    capacity: usize,
}

#[derive(Debug)]
struct StoredSession {
    record: Record,
    /// Whether the session belongs to somebody: a later request sent its cookie, or a user logged in with it.
    in_use: bool,
    last_used: Instant,
}

impl MemorySessionStore {
    /// How often the expired sessions are removed.
    pub const PURGE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

    /// Keeps at most `capacity` sessions.
    pub fn new(capacity: usize) -> Self {
        MemorySessionStore {
            sessions: Arc::default(),
            last_purge: Arc::default(),
            capacity: capacity.max(1),
        }
    }

    fn sessions(&self) -> MutexGuard<'_, HashMap<Id, StoredSession>> {
        self.sessions.lock().expect("session store lock")
    }

    /// Number of stored sessions, including expired ones that were not removed yet.
    pub fn len(&self) -> usize {
        self.sessions().len()
    }

    /// Whether no session is stored.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Removes the expired sessions.
    pub fn purge(&self) {
        let now = time::OffsetDateTime::now_utc();
        self.sessions()
            .retain(|_, session| session.record.expiry_date > now);
    }

    fn purge_when_due(&self) {
        let mut last_purge = self.last_purge.lock().expect("session store lock");
        if last_purge.is_some_and(|last| last.elapsed() < Self::PURGE_INTERVAL) {
            return;
        }
        *last_purge = Some(Instant::now());
        drop(last_purge);
        self.purge();
    }

    /// Makes room for new sessions; a tenth at once, so that a flood does not pay for this on every request.
    fn evict(&self, sessions: &mut HashMap<Id, StoredSession>) {
        let count = (self.capacity / 10).max(1);
        let mut candidates: Vec<(bool, Instant, Id)> = sessions
            .iter()
            .map(|(id, session)| (session.in_use, session.last_used, *id))
            .collect();
        let count = count.min(candidates.len());
        if count < candidates.len() {
            candidates
                .select_nth_unstable_by_key(count, |(in_use, last_used, _)| (*in_use, *last_used));
        }
        for (_, _, id) in &candidates[..count] {
            sessions.remove(id);
        }
        tracing::warn!(
            "The limit of {} sessions (proxy.max-sessions) is reached, removed {count} unused ones",
            self.capacity
        );
    }
}

#[async_trait::async_trait]
impl tower_sessions::SessionStore for MemorySessionStore {
    async fn create(&self, record: &mut Record) -> tower_sessions::session_store::Result<()> {
        self.purge_when_due();
        let mut sessions = self.sessions();
        if sessions.len() >= self.capacity {
            self.evict(&mut sessions);
        }
        while sessions.contains_key(&record.id) {
            record.id = Id::default();
        }
        // the session gets a new id when a user logs in, which must not make it look unused (without
        // authentication every visitor has a user right away, which says nothing)
        let logged_in = record
            .data
            .get(SESSION_KEY)
            .and_then(|data| data.pointer("/user/id"))
            .and_then(|id| id.as_str())
            .is_some_and(|id| !id.starts_with(crate::auth::none::ANONYMOUS_PREFIX));
        sessions.insert(
            record.id,
            StoredSession {
                record: record.clone(),
                in_use: logged_in,
                last_used: Instant::now(),
            },
        );
        Ok(())
    }

    async fn save(&self, record: &Record) -> tower_sessions::session_store::Result<()> {
        // only a session that still exists is updated: a request that loaded the session before the user
        // logged out must not bring it back when it finishes (new sessions use `create`)
        if let Some(stored) = self.sessions().get_mut(&record.id) {
            stored.record = record.clone();
        }
        Ok(())
    }

    async fn load(&self, id: &Id) -> tower_sessions::session_store::Result<Option<Record>> {
        let now = time::OffsetDateTime::now_utc();
        Ok(self
            .sessions()
            .get_mut(id)
            .filter(|session| session.record.expiry_date > now)
            .map(|session| {
                session.in_use = true;
                session.last_used = Instant::now();
                session.record.clone()
            }))
    }

    async fn delete(&self, id: &Id) -> tower_sessions::session_store::Result<()> {
        self.sessions().remove(id);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_memory_store_removes_expired_sessions() {
        use tower_sessions::SessionStore;

        let store = MemorySessionStore::new(100);
        let record = |minutes: i64| Record {
            id: Id::default(),
            data: Default::default(),
            expiry_date: time::OffsetDateTime::now_utc() + time::Duration::minutes(minutes),
        };
        let mut expired = record(-1);
        let mut active = record(30);
        store.create(&mut expired).await.unwrap();
        store.create(&mut active).await.unwrap();
        assert!(store.load(&expired.id).await.unwrap().is_none());
        assert!(store.load(&active.id).await.unwrap().is_some());
        assert_eq!(store.len(), 2);

        store.purge();
        assert_eq!(store.len(), 1);
        assert!(store.load(&active.id).await.unwrap().is_some());
        store.delete(&active.id).await.unwrap();
        assert!(store.is_empty());

        // a deleted session (logged out) is not brought back by a request that finishes later
        store.save(&active).await.unwrap();
        assert!(store.load(&active.id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_flood_of_sessions_does_not_push_out_the_visitors() {
        use tower_sessions::SessionStore;

        let store = MemorySessionStore::new(1000);
        let record = || Record {
            id: Id::default(),
            data: Default::default(),
            expiry_date: time::OffsetDateTime::now_utc() + time::Duration::minutes(30),
        };
        let mut visitors = Vec::new();
        for _ in 0..200 {
            let mut visitor = record();
            store.create(&mut visitor).await.unwrap();
            store.load(&visitor.id).await.unwrap();
            visitors.push(visitor.id);
        }
        for _ in 0..20_000 {
            store.create(&mut record()).await.unwrap();
        }
        assert!(store.len() <= 1000);
        for id in &visitors {
            assert!(
                store.load(id).await.unwrap().is_some(),
                "a visitor lost their session"
            );
        }

        // a script that does send its cookies pushes out the ones that are not used, not the active ones
        for index in 0..20_000 {
            let mut session = record();
            store.create(&mut session).await.unwrap();
            store.load(&session.id).await.unwrap();
            if index % 100 == 0 {
                store.load(&visitors[0]).await.unwrap();
            }
        }
        assert!(store.len() <= 1000);
        assert!(store.load(&visitors[0]).await.unwrap().is_some());
    }

    #[test]
    fn cookie_names_match_the_java_implementation() {
        assert_eq!(cookie_name(false), "JSESSIONID");
        assert_eq!(cookie_name(true), "SESSION");
    }

    #[test]
    fn parses_same_site_values() {
        assert_eq!(same_site("Lax"), tower_sessions::cookie::SameSite::Lax);
        assert_eq!(
            same_site("strict"),
            tower_sessions::cookie::SameSite::Strict
        );
        assert_eq!(same_site("None"), tower_sessions::cookie::SameSite::None);
        assert_eq!(same_site("nonsense"), tower_sessions::cookie::SameSite::Lax);
    }

    #[test]
    fn generates_unique_tokens() {
        let first = generate_token();
        let second = generate_token();
        assert_eq!(first.len(), 48);
        assert_ne!(first, second);
    }

    #[test]
    fn csrf_tokens_are_compared_exactly() {
        let data = SessionData {
            oidc_request: None,
            oidc_tokens: None,
            csrf_token: Some("abc".into()),
            ..Default::default()
        };
        assert!(data.csrf_token_matches("abc"));
        assert!(!data.csrf_token_matches("abd"));
        assert!(!data.csrf_token_matches(""));
        assert!(!SessionData::default().csrf_token_matches("abc"));
    }

    #[test]
    fn session_data_round_trips_through_json() {
        let data = SessionData {
            oidc_request: None,
            oidc_tokens: None,
            user: Some(AuthenticatedUser::new("jack", vec!["scientists".into()])),
            csrf_token: Some("token".into()),
            auth_success_url: Some("/app/01_hello".into()),
            user_initiated_logout: true,
        };
        let json = serde_json::to_string(&data).expect("serialises");
        let restored: SessionData = serde_json::from_str(&json).expect("deserialises");
        assert_eq!(restored, data);
    }
}
