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

//! Shared state of the ShinyProxy server.

use std::collections::BTreeMap;
use std::sync::Arc;

use containerproxy::auth::{self, AuthBackend, AuthenticatedUser};
use containerproxy::backend::{self, ContainerBackend, PortAllocator};
use containerproxy::config::{RawConfig, Settings};
use containerproxy::dataplane::WebSocketCounter;
use containerproxy::events::EventBus;
use containerproxy::model::runtime_value::{RuntimeValue, RuntimeValueRegistry};
use containerproxy::model::spec::ProxySpec;
use containerproxy::service::{
    AllowedParametersForUser, AppRecoveryService, Identifiers, LogService, ParameterValues,
    ProxyService, ReleaseService,
};
use containerproxy::spec::expression::{ExpressionContextBuilder, SpelResolver};
use containerproxy::spec::SpecProvider;
use containerproxy::stat::Metrics;
use containerproxy::store::{
    HeartbeatStore, MemoryHeartbeatStore, MemoryProxyStore, ProxyStore, RedisStores,
};
use containerproxy::web::{SecurityHeaders, TemplateEngine};

use super::protection::{ClientAddress, LoginGuard, Throttle};

use crate::spec_provider::{ShinyProxySpecProvider, SpecError};
use crate::web::model::LogoInfo;

/// Everything the request handlers need.
pub struct AppState {
    /// The raw configuration (for dynamic property lookups).
    pub raw: RawConfig,
    /// The typed configuration.
    pub settings: Settings,
    /// Identifiers of this server and its configuration.
    pub identifiers: Identifiers,
    /// The app definitions.
    pub specs: ShinyProxySpecProvider,
    /// The authentication backend.
    pub auth: Arc<dyn AuthBackend>,
    /// The OpenID Connect backend, when it is the configured one (the endpoints of the flow need it).
    pub openid: Option<Arc<containerproxy::auth::openid::OpenIdAuthenticationBackend>>,
    /// Validates bearer tokens of API clients (`proxy.oauth2.*`), when configured.
    pub bearer: Option<Arc<containerproxy::auth::bearer::BearerTokenAuthenticator>>,
    /// Fetches the groups of a user from Microsoft Graph (`proxy.ms-graph.*`), when configured.
    pub ms_graph: Option<Arc<containerproxy::auth::msgraph::MicrosoftGraphGroupFetcher>>,
    /// The template engine.
    pub templates: TemplateEngine,
    /// Security headers added to every response.
    pub security_headers: SecurityHeaders,
    /// Whether the container backend supports pausing apps.
    pub pause_supported: bool,
    /// The proxy lifecycle service.
    pub proxies: Arc<ProxyService>,
    /// Where running proxies are stored.
    pub store: Arc<dyn ProxyStore>,
    /// Last heartbeat per proxy.
    pub heartbeats: Arc<dyn HeartbeatStore>,
    /// The container backend.
    pub backend: Arc<dyn ContainerBackend>,
    /// Recovery of apps that are still running (`proxy.recover-running-proxies`).
    pub recovery: Arc<AppRecoveryService>,
    /// Releases apps that are inactive or too old.
    pub release: Arc<ReleaseService>,
    /// Which server of the realm does the work that must happen once.
    pub leader: Arc<dyn containerproxy::service::LeaderService>,
    /// The Redis leader election, when this server takes part in one.
    pub redis_leader: Option<Arc<containerproxy::service::RedisLeaderService>>,
    /// Counts the users that are logged in (`absolute_users_logged_in`).
    pub sessions: Arc<dyn containerproxy::service::SessionService>,
    /// The Redis session service, when the sessions live in Redis (it refreshes its counts on a timer).
    redis_sessions: Option<Arc<containerproxy::service::RedisSessionService>>,
    /// The Redis session store, used by the session layer of the server.
    pub session_store: Option<containerproxy::store::RedisSessionStore>,
    /// Checks whether this server runs the latest configuration of the realm (`proxy.version`).
    pub latest_config: Option<Arc<containerproxy::service::LatestConfigService>>,
    /// The context path with its trailing slash, computed once (it is needed on every request).
    context_path_with_slash: String,
    /// The parsed `SHINYPROXY_HTTP_HEADERS` of the running proxies, keyed by proxy id and start time.
    ///
    /// Parsing the JSON per request showed up in the profile of the proxy path; the headers of a proxy
    /// never change while it runs.
    /// Serializes the starts of one user, see [`AppState::lock_starts`].
    start_locks: StartLocks,
    /// Limits the failed logins (`proxy.max-failed-logins`).
    pub logins: LoginGuard,
    /// Limits the starts of apps (`proxy.max-app-starts-per-minute`).
    starts: Throttle<StartedBy>,
    /// Limits the issue reports, each of which is a mail.
    issues: Throttle<StartedBy>,
    proxy_header_cache:
        dashmap::DashMap<String, (i64, Arc<std::collections::BTreeMap<String, String>>)>,
    /// The scalers of the app definitions that use pre-started, shared containers.
    pub sharing_scalers: Vec<Arc<containerproxy::service::ProxySharingScaler>>,
    /// Usage statistics of this server (`/actuator/prometheus`).
    pub metrics: Arc<Metrics>,
    /// Collects the output of the containers (`proxy.container-log-path`).
    pub logs: Arc<LogService>,
    /// Open WebSocket tunnels (`/actuator/recyclable`).
    pub websockets: Arc<WebSocketCounter>,
    /// All known runtime value keys (engine + ShinyProxy).
    pub runtime_values: RuntimeValueRegistry,
    /// Cached logo data URIs, keyed by the configured URL.
    logo_cache: dashmap::DashMap<String, Option<String>>,
}

impl std::fmt::Debug for AppState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AppState")
            .field("instance_id", &self.identifiers.instance_id)
            .field("specs", &self.specs.specs().len())
            .field("auth", &self.auth.name())
            .finish()
    }
}

/// Errors while building the state.
#[derive(Debug, thiserror::Error)]
pub enum StateError {
    #[error(transparent)]
    Specs(#[from] SpecError),
    #[error(transparent)]
    Auth(#[from] auth::CreateError),
    #[error(transparent)]
    Backend(#[from] backend::CreateError),
    #[error(transparent)]
    Templates(#[from] containerproxy::web::TemplateError),
    #[error("{0}")]
    Store(String),
    /// A configuration that the Java implementation refuses as well.
    #[error("{0}")]
    Configuration(String),
}

impl AppState {
    /// Builds the state from the loaded configuration.
    ///
    /// Asynchronous because some container backends (Kubernetes) connect to their API when they are
    /// created.
    pub async fn new(raw: RawConfig, settings: Settings) -> Result<Self, StateError> {
        // TLS clients (Kubernetes, AWS, LDAP, OpenID Connect) need a chosen crypto provider
        containerproxy::install_crypto_provider();

        let identifiers =
            Identifiers::from_config(&raw, std::env::var("SP_KUBE_POD_NAME").ok().as_deref());
        let specs = ShinyProxySpecProvider::from_settings(&settings)?;
        let auth = auth::create(&settings)?;
        // the OpenID Connect endpoints need the backend itself, not just the trait
        let openid = if auth.name() == containerproxy::auth::openid::NAME {
            Some(Arc::new(
                containerproxy::auth::openid::OpenIdAuthenticationBackend::new(&settings)
                    .map_err(auth::CreateError::Configuration)?,
            ))
        } else {
            None
        };
        let templates = TemplateEngine::new(
            settings
                .proxy
                .template_path
                .as_ref()
                .map(std::path::PathBuf::from),
        )?;
        // groups from Microsoft Graph replace the groups of the token when configured
        let ms_graph =
            match containerproxy::auth::msgraph::MicrosoftGraphGroupFetcher::from_settings(
                &settings,
            ) {
                Some(Ok(fetcher)) => Some(fetcher),
                Some(Err(error)) => return Err(auth::CreateError::Configuration(error).into()),
                None => None,
            };

        let security_headers = SecurityHeaders::from_settings(&settings);

        let settings = Arc::new(settings);
        let runtime_values = Arc::new(
            RuntimeValueRegistry::engine().with_keys(crate::runtime_values::SHINYPROXY_KEYS),
        );
        // `proxy.store-mode: Redis` shares the state with the other servers of the realm, and
        // `spring.session.store-type: redis` shares the sessions; both need a connection
        let redis_sessions_wanted = settings.spring.session.is_redis();
        // Sentinel is not implemented: connecting to `spring.data.redis.host` (localhost by default)
        // instead would send the password to the wrong server, so the server refuses to start
        if settings.spring.data.redis.sentinel.master.is_some()
            && (redis_sessions_wanted || settings.proxy.store_mode().eq_ignore_ascii_case("redis"))
        {
            return Err(StateError::Store(
                "Redis Sentinel (spring.data.redis.sentinel.*) is not supported by this \
                 implementation; configure spring.data.redis.host/port of the Redis master instead"
                    .to_string(),
            ));
        }
        let mut port_registry: Option<Box<dyn containerproxy::backend::ports::PortRegistry>> = None;
        let mut redis_stores: Option<RedisStores> = None;
        let (store, heartbeats): (Arc<dyn ProxyStore>, Arc<dyn HeartbeatStore>) =
            if settings.proxy.store_mode().eq_ignore_ascii_case("redis") {
                let url = RedisStores::url_of(&settings);
                let stores = RedisStores::connect(
                    &url,
                    identifiers.realm_id.as_deref(),
                    runtime_values.clone(),
                )
                .map_err(StateError::Store)?;
                tracing::info!("Using the Redis store ({})", RedisStores::redacted(&url));
                // the host ports are allocated through Redis as well, so that two servers never publish
                // the same port
                port_registry = Some(Box::new(containerproxy::store::RedisPortRegistry::new(
                    stores.clone(),
                )));
                redis_stores = Some(stores.clone());
                (
                    Arc::new(stores.proxy_store()),
                    Arc::new(stores.heartbeat_store()),
                )
            } else {
                if redis_sessions_wanted {
                    // the sessions live in Redis even though the apps are kept in memory
                    let url = RedisStores::url_of(&settings);
                    let stores = RedisStores::connect(
                        &url,
                        identifiers.realm_id.as_deref(),
                        runtime_values.clone(),
                    )
                    .map_err(StateError::Store)?;
                    tracing::info!(
                        "Using Redis for the sessions ({})",
                        RedisStores::redacted(&url)
                    );
                    redis_stores = Some(stores);
                }
                (
                    Arc::new(MemoryProxyStore::new(
                        settings.proxy.username_case_sensitive(),
                    )),
                    Arc::new(MemoryHeartbeatStore::new()),
                )
            };

        let port_allocator = Arc::new(match port_registry {
            Some(registry) => PortAllocator::with_registry(
                registry,
                settings.proxy.docker.port_range_start(),
                settings.proxy.docker.port_range_max(),
            ),
            None => PortAllocator::new(
                settings.proxy.docker.port_range_start(),
                settings.proxy.docker.port_range_max(),
            ),
        });

        let backend = backend::create_async(
            &settings,
            backend::BackendContext {
                port_allocator: port_allocator.clone(),
                registry: runtime_values.clone(),
                realm_id: identifiers.realm_id.clone(),
                // the authorized Kubernetes patches and manifests of an app are evaluated with the
                // access control of the server; without a user the open ones apply
                access_check: Some(Arc::new(|access| {
                    access.map(|access| access.is_open()).unwrap_or(true)
                })),
            },
        )
        .await?;
        let recovery = Arc::new(AppRecoveryService::new(&settings, &identifiers));
        let proxies = Arc::new(ProxyService::new(
            settings.clone(),
            &identifiers,
            store.clone(),
            heartbeats.clone(),
            backend.clone(),
            EventBus::new(),
        ));

        let metrics = Arc::new(Metrics::new(
            settings.proxy.usage_stats_micrometer_prefix.as_deref(),
            &identifiers,
        ));
        for spec in specs.specs() {
            let indexes: Vec<i64> = spec
                .container_specs
                .iter()
                .map(|container| container.index)
                .collect();
            metrics.register_spec(&spec.id, &indexes);
        }
        let logs = Arc::new(LogService::new(&settings));
        logs.initialize();

        // in a high availability setup the servers elect a leader that does the work of the realm
        let (leader, redis_leader): (
            Arc<dyn containerproxy::service::LeaderService>,
            Option<Arc<containerproxy::service::RedisLeaderService>>,
        ) = match &redis_stores {
            Some(stores) => {
                let service = Arc::new(containerproxy::service::RedisLeaderService::new(
                    stores.leader_lock(),
                    identifiers.runtime_id.clone(),
                ));
                (service.clone(), Some(service))
            }
            None => (
                Arc::new(containerproxy::service::MemoryLeaderService::new()),
                None,
            ),
        };

        // the sessions of a realm are shared through Redis when Spring Session is configured that way
        let session_timeout = settings.session_timeout();
        let session_store = match (&redis_stores, redis_sessions_wanted) {
            (Some(stores), true) => Some(stores.session_store(
                identifiers.realm_id.as_deref(),
                crate::VERSION,
                session_timeout,
            )),
            _ => None,
        };
        let (sessions, redis_sessions): (
            Arc<dyn containerproxy::service::SessionService>,
            Option<Arc<containerproxy::service::RedisSessionService>>,
        ) = match &session_store {
            Some(store) => {
                let service = Arc::new(containerproxy::service::RedisSessionService::new(
                    store.clone(),
                ));
                (service.clone(), Some(service))
            }
            None => (
                Arc::new(containerproxy::service::MemorySessionService::new(
                    session_timeout,
                )),
                None,
            ),
        };

        // a rolling update publishes its `proxy.version` in Redis; a server that runs an older
        // configuration steps out of the leader election (`RedisCheckLatestConfigService`)
        let latest_config = match (&redis_stores, &redis_leader) {
            (Some(stores), Some(election)) => {
                Some(Arc::new(containerproxy::service::LatestConfigService::new(
                    stores.version_store(),
                    election.clone(),
                    identifiers.version,
                    identifiers.instance_id.clone(),
                )))
            }
            _ => None,
        };

        // ECS Fargate refuses some app definitions; the check happens at startup, as in Java
        if settings
            .proxy
            .container_backend()
            .eq_ignore_ascii_case("ecs")
        {
            for spec in specs.specs() {
                containerproxy::backend::ecs::EcsConfig::validate_spec(spec)
                    .map_err(StateError::Configuration)?;
            }
        }

        // apps with `minimum-seats-available` keep containers running that the users share
        let mut sharing_scalers = Vec::new();
        for spec in specs.specs() {
            let extension = containerproxy::service::ProxySharingSpecExtension::of(spec);
            if !extension.enabled() {
                continue;
            }
            extension
                .validate(&spec.id)
                .map_err(StateError::Configuration)?;
            // pre-initialized containers cannot be recovered, exactly as in the Java implementation
            if settings.proxy.recover_running_proxies() {
                return Err(StateError::Configuration(format!(
                    "Spec {} is invalid: cannot use pre-initialized containers together with \
                     proxy.recover-running-proxies",
                    spec.id
                )));
            }

            // with `store-mode: Redis` the servers of the realm share their pre-started containers
            let (seats, delegates): (
                Arc<dyn containerproxy::service::SeatStore>,
                Arc<dyn containerproxy::service::DelegateProxyStore>,
            ) = match &redis_stores {
                Some(stores) => (
                    Arc::new(stores.seat_store(&spec.id)),
                    Arc::new(stores.delegate_proxy_store(&spec.id)),
                ),
                None => (
                    Arc::new(containerproxy::service::MemorySeatStore::new()),
                    Arc::new(containerproxy::service::MemoryDelegateProxyStore::new()),
                ),
            };
            let wait_time =
                containerproxy::service::ProxySharingDispatcher::seat_wait_time(&settings)
                    .map_err(StateError::Configuration)?;
            let dispatcher = Arc::new(containerproxy::service::ProxySharingDispatcher::new(
                spec.id.clone(),
                seats.clone(),
                delegates.clone(),
                wait_time,
            ));
            proxies.register_sharing(spec.id.clone(), dispatcher.clone());

            let pending = dispatcher.clone();
            let scaler = Arc::new(containerproxy::service::ProxySharingScaler::new(
                spec.clone(),
                seats,
                delegates,
                backend.clone(),
                settings.clone(),
                &identifiers,
                leader.clone(),
                format!(
                    "{}app_proxy/",
                    match settings.server.context_path() {
                        path if path.is_empty() => "/".to_string(),
                        path => format!("{path}/"),
                    }
                ),
                Arc::new(move || pending.pending_count() as i64),
            ));
            sharing_scalers.push(scaler);
        }

        let release = Arc::new(ReleaseService::new(
            &settings,
            proxies.clone(),
            heartbeats.clone(),
            leader.clone(),
        ));

        Ok(AppState {
            raw,
            settings: (*settings).clone(),
            identifiers,
            specs,
            auth,
            openid,
            bearer: containerproxy::auth::bearer::BearerTokenAuthenticator::from_settings(
                &settings,
            )
            .map(Arc::new),
            ms_graph: ms_graph.map(Arc::new),
            templates,
            security_headers,
            pause_supported: backend.supports_pause(),
            proxies,
            store,
            heartbeats,
            recovery,
            release,
            leader,
            redis_leader,
            sessions,
            redis_sessions,
            session_store,
            latest_config,
            context_path_with_slash: {
                let path = settings.server.context_path();
                if path.is_empty() {
                    "/".to_string()
                } else {
                    format!("{path}/")
                }
            },
            proxy_header_cache: dashmap::DashMap::new(),
            logins: LoginGuard::new(settings.proxy.max_failed_logins()),
            starts: Throttle::new(
                settings.proxy.max_app_starts_per_minute(),
                std::time::Duration::from_secs(60),
            ),
            issues: Throttle::new(10, std::time::Duration::from_secs(5 * 60)),
            start_locks: StartLocks::default(),
            sharing_scalers,
            metrics,
            logs,
            websockets: Arc::new(WebSocketCounter::new()),
            backend,
            runtime_values: (*runtime_values).clone(),
            logo_cache: dashmap::DashMap::new(),
        })
    }

    /// Starts the background work of the server: taking over the apps that are still running.
    ///
    /// Until this finished, the server answers 503 with the startup page, exactly like the Java
    /// `AppRecoveryFilter`. Called by `main` and by the test harness, so that both go through the same
    /// startup sequence.
    pub fn spawn_startup_tasks(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        // the metrics and the container logs follow the events of the server (this needs a runtime,
        // hence not in `new`)
        self.metrics.subscribe(self.proxies.events());
        self.logs.subscribe(
            self.proxies.events(),
            self.backend.clone(),
            self.leader.clone(),
        );

        // the pre-started containers of the shared apps are created and removed by their scaler; the
        // seats a user gives back are handled as the events come in
        for scaler in &self.sharing_scalers {
            scaler.clone().spawn();
        }
        if !self.sharing_scalers.is_empty() {
            // a seat that is not handled is lost, and handling one can take as long as starting a container:
            // so one task only listens (and never falls behind) and another one does the work
            let (released, mut seats) = tokio::sync::mpsc::unbounded_channel();
            let mut events = self.proxies.events().subscribe();
            tokio::spawn(async move {
                while let Some(event) = EventBus::next(&mut events).await {
                    if let containerproxy::events::Event::SeatReleased {
                        spec_id,
                        seat_id,
                        crashed,
                        ..
                    } = event
                    {
                        if released.send((spec_id, seat_id, crashed)).is_err() {
                            break;
                        }
                    }
                }
            });
            let state = self.clone();
            tokio::spawn(async move {
                while let Some((spec_id, seat_id, crashed)) = seats.recv().await {
                    for scaler in &state.sharing_scalers {
                        if scaler.spec().id == spec_id {
                            scaler.seat_released(&seat_id, crashed).await;
                        }
                    }
                }
            });
        }

        // the counts of logged in users are refreshed on a timer when they come from Redis
        if let Some(sessions) = &self.redis_sessions {
            sessions.clone().spawn_refresh();
        }

        // a user whose session expired is logged out like one who signs out (`UserService`
        // `onHttpSessionDestroyedEvent`): their apps stop when they say so, and the logout is counted
        let state = self.clone();
        // checked twice per timeout (at most every 30 seconds), so a logout follows the expiry closely
        let check_every = (self.settings.session_timeout() / 2).clamp(
            std::time::Duration::from_secs(1),
            std::time::Duration::from_secs(30),
        );
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(check_every);
            loop {
                ticker.tick().await;
                for user_id in state.sessions.take_expired_users() {
                    tracing::info!("User logged out [user: {user_id}]");
                    state
                        .proxies
                        .events()
                        .publish(containerproxy::events::Event::UserLoggedOut {
                            user_id: user_id.clone(),
                            expired: true,
                        });
                    state.stop_apps_on_logout(&user_id);
                }
            }
        });

        // take part in the leader election (and become the leader immediately when this server is alone),
        // unless a newer configuration is already running in this realm
        if let Some(latest) = &self.latest_config {
            latest.initialize();
            latest.clone().spawn();
        }
        if let Some(election) = &self.redis_leader {
            election.elect();
            election.clone().spawn();
        }

        let state = self.clone();
        tokio::spawn(async move {
            state
                .recovery
                .recover(&state.backend, &state.store, &state.heartbeats)
                .await;

            // the timers that release inactive and expired apps run for the lifetime of the process
            state.release.clone().spawn();
        })
    }

    /// Stops the apps of a user that logged out (or whose session expired) when they say so
    /// (`proxy.default-stop-proxy-on-logout` is true by default), in the background.
    pub fn stop_apps_on_logout(self: &Arc<Self>, user_id: &str) {
        let state = self.clone();
        let user_id = user_id.to_string();
        tokio::spawn(async move {
            state
                .release
                .on_logout(&user_id, &|proxy| state.stop_on_logout(proxy))
                .await;
        });
    }

    /// Whether an app is stopped when its user logs out (`DefaultProxyLogoutStrategy.shouldBeStopped`).
    pub fn stop_on_logout(&self, proxy: &containerproxy::model::proxy::Proxy) -> bool {
        // the app definition wins over the global default (which is true)
        if let Some(stop_on_logout) = proxy
            .spec_id
            .as_deref()
            .and_then(|spec_id| self.specs.spec(spec_id))
            .and_then(|spec| spec.stop_on_logout)
        {
            return stop_on_logout;
        }
        self.settings.proxy.default_stop_proxy_on_logout()
    }

    /// The context path, always ending with a slash (`ContextPathHelper.withEndingSlash`).
    pub fn context_path_with_slash(&self) -> &str {
        &self.context_path_with_slash
    }

    /// The options of a request that is forwarded to an app (or to Grafana): the extra headers, and the
    /// credentials of the user at ShinyProxy that must not reach it (the session cookie, and the
    /// `Authorization` header when ShinyProxy authenticated the request with it).
    pub fn forward_options(
        &self,
        extra_headers: Arc<std::collections::BTreeMap<String, String>>,
        session: &tower_sessions::Session,
        request: &axum::extract::Request,
    ) -> containerproxy::dataplane::http::ForwardOptions {
        let cookie_name =
            containerproxy::web::session::cookie_name(self.settings.spring.session.is_redis());
        containerproxy::dataplane::http::ForwardOptions {
            extra_headers,
            force_identity_encoding: false,
            hidden_cookie: session
                .id()
                .map(|id| (cookie_name.to_string(), id.to_string())),
            hide_authorization: request
                .extensions()
                .get::<super::router::CredentialsInHeader>()
                .is_some(),
        }
    }

    /// The `SHINYPROXY_HTTP_HEADERS` of a proxy, parsed once per proxy instead of once per request.
    pub fn proxy_headers(
        &self,
        proxy: &containerproxy::model::proxy::Proxy,
    ) -> Arc<std::collections::BTreeMap<String, String>> {
        use containerproxy::model::runtime_value::HTTP_HEADERS;

        let stamp = proxy.startup_timestamp;
        if let Some(entry) = self.proxy_header_cache.get(&proxy.id) {
            if entry.value().0 == stamp {
                return entry.value().1.clone();
            }
        }
        let headers: Arc<std::collections::BTreeMap<String, String>> = Arc::new(
            proxy
                .runtime_values
                .get(&HTTP_HEADERS)
                .and_then(|value| value.data.parse_json())
                .unwrap_or_default(),
        );
        // entries of stopped proxies are trimmed opportunistically, so the cache cannot grow without bound
        if self.proxy_header_cache.len() > 4096 {
            self.proxy_header_cache.clear();
        }
        self.proxy_header_cache
            .insert(proxy.id.clone(), (stamp, headers.clone()));
        headers
    }

    /// The context path without a trailing slash (empty for the root).
    pub fn context_path(&self) -> String {
        self.settings.server.context_path()
    }

    /// Builds an expression resolver for the given user.
    pub fn resolver(&self, user: Option<&AuthenticatedUser>) -> SpelResolver {
        let mut builder = ExpressionContextBuilder::new().process_environment();
        if let Some(user) = user {
            builder = builder.user(user.to_user_context());
        }
        SpelResolver::new(builder.build())
    }

    /// The Grafana this server proxies to (`proxy.monitoring.grafana-url`), without a trailing slash.
    pub fn grafana_url(&self) -> Option<String> {
        grafana_url(&self.settings)
    }

    /// Whether a user may use a value set of the parameters of an app (`AccessControlEvaluationService`).
    pub fn has_value_set_access(
        &self,
        user: Option<&AuthenticatedUser>,
        spec: &ProxySpec,
        access: Option<&containerproxy::model::spec::AccessControl>,
    ) -> bool {
        let Some(access) = access else {
            // a value set without access control may be used by everyone
            return true;
        };

        if access.has_strict_expression_access() {
            let expression = access.strict_expression.clone().unwrap_or_default();
            match self.resolver(user).boolean_expression(&expression) {
                Ok(true) => {}
                Ok(false) => return false,
                Err(error) => {
                    tracing::warn!(
                        "cannot evaluate access-strict-expression of a value set of {}: {error}",
                        spec.id
                    );
                    return false;
                }
            }
        }

        if access.is_open() {
            return true;
        }

        if let Some(user) = user {
            if access.groups().iter().any(|group| user.is_member_of(group)) {
                return true;
            }
            if access
                .users()
                .iter()
                .any(|allowed| self.username_equals(&user.id, allowed))
            {
                return true;
            }
        }

        if access.has_expression_access() {
            let expression = access.expression.clone().unwrap_or_default();
            return match self.resolver(user).boolean_expression(&expression) {
                Ok(value) => value,
                Err(error) => {
                    tracing::warn!(
                        "cannot evaluate access-expression of a value set of {}: {error}",
                        spec.id
                    );
                    false
                }
            };
        }

        false
    }

    /// The values, combinations and defaults of the parameters of an app for this user.
    ///
    /// `previous` are the values of the app that is being resumed, so that the form shows them again.
    pub fn allowed_parameters(
        &self,
        user: Option<&AuthenticatedUser>,
        spec: &ProxySpec,
        previous: Option<&ParameterValues>,
    ) -> AllowedParametersForUser {
        containerproxy::service::allowed_parameters_for_user(spec, previous, &|access| {
            self.has_value_set_access(user, spec, access)
        })
    }

    /// Turns the parameters a user chose into the runtime values of the proxy.
    pub fn parse_parameters(
        &self,
        user: Option<&AuthenticatedUser>,
        spec: &ProxySpec,
        provided: Option<&std::collections::BTreeMap<String, String>>,
    ) -> Result<Vec<RuntimeValue>, containerproxy::service::InvalidParameters> {
        let parsed =
            containerproxy::service::parse_and_validate_request(spec, provided, &|access| {
                self.has_value_set_access(user, spec, access)
            })?;
        Ok(match parsed {
            Some((names, values)) => vec![
                RuntimeValue::json(
                    &containerproxy::model::runtime_value::PARAMETER_NAMES,
                    names,
                ),
                RuntimeValue::json(
                    &containerproxy::model::runtime_value::PARAMETER_VALUES,
                    values,
                ),
            ],
            None => Vec::new(),
        })
    }

    /// Builds an expression resolver for a running proxy (custom app details, issue reports).
    pub fn resolver_for_proxy(
        &self,
        user: Option<&AuthenticatedUser>,
        proxy: &containerproxy::model::proxy::Proxy,
        spec: Option<&ProxySpec>,
    ) -> SpelResolver {
        let mut builder = ExpressionContextBuilder::new()
            .process_environment()
            .proxy(proxy.clone());
        if let Some(user) = user {
            builder = builder.user(user.to_user_context());
        }
        if let Some(spec) = spec {
            builder = builder.spec(spec.clone());
        }
        SpelResolver::new(builder.build())
    }

    /// The title of the UI, with expressions resolved (`proxy.title`).
    pub fn resolve_title(&self, user: Option<&AuthenticatedUser>) -> String {
        let title = self.settings.proxy.title();
        if !spel::contains_expression(title) {
            return title.to_string();
        }
        match self.resolver(user).evaluate_to_string(title) {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!("cannot resolve proxy.title: {error}");
                title.to_string()
            }
        }
    }

    /// The logo of the UI, with expressions resolved and `file://` URLs inlined (`proxy.logo-url`).
    pub fn resolve_logo(&self, user: Option<&AuthenticatedUser>) -> Option<String> {
        let logo = self.settings.proxy.logo_url.as_deref()?;
        let resolved = if spel::contains_expression(logo) {
            match self.resolver(user).evaluate_to_string(logo) {
                Ok(value) => value,
                Err(error) => {
                    tracing::warn!("cannot resolve proxy.logo-url: {error}");
                    return None;
                }
            }
        } else {
            logo.to_string()
        };
        self.resolve_image_uri(&resolved)
    }

    /// Resolves an image URI, inlining `file://` URLs as data URIs (`BaseController.resolveImageURI`).
    pub fn resolve_image_uri(&self, uri: &str) -> Option<String> {
        if uri.trim().is_empty() {
            return None;
        }
        if let Some(cached) = self.logo_cache.get(uri) {
            return cached.clone();
        }
        let resolved = if uri.to_ascii_lowercase().starts_with("file://") {
            inline_file_uri(uri)
        } else {
            Some(uri.to_string())
        };
        self.logo_cache.insert(uri.to_string(), resolved.clone());
        resolved
    }

    /// Logo information of an app, falling back to the configured defaults.
    pub fn app_logo(&self, spec: &ProxySpec) -> Option<LogoInfo> {
        let proxy = &self.settings.proxy;
        let src = spec
            .logo_url
            .as_deref()
            .and_then(|url| self.resolve_image_uri(url))
            .or_else(|| {
                proxy
                    .default_app_logo_url
                    .as_deref()
                    .and_then(|url| self.resolve_image_uri(url))
            })?;
        Some(LogoInfo {
            src,
            width: spec
                .logo_width
                .clone()
                .or_else(|| proxy.default_app_logo_width.clone().map(String::from)),
            height: spec
                .logo_height
                .clone()
                .or_else(|| proxy.default_app_logo_height.clone().map(String::from)),
            style: spec
                .logo_style
                .clone()
                .or_else(|| proxy.default_app_logo_style.clone()),
            classes: spec
                .logo_classes
                .clone()
                .or_else(|| proxy.default_app_logo_classes.clone()),
        })
    }

    /// The URL of an app on the index page (`Thymeleaf.getAppUrl`).
    pub fn app_url(&self, spec: &ProxySpec) -> String {
        let external = ShinyProxySpecProvider::external(spec).external_url;
        if let Some(url) = external.filter(|url| !url.trim().is_empty()) {
            return url;
        }
        let mut url = format!("{}app/{}", self.context_path_with_slash(), spec.id);
        if ShinyProxySpecProvider::hide_navbar_on_main_page_link(spec) {
            url.push_str("?sp_hide_navbar=true");
        }
        url
    }

    /// Whether the user may access the app (`ProxyAccessControlService.canAccess`).
    ///
    /// Access expressions are evaluated with the user's context; the strict expression must always
    /// hold, exactly like in the Java `AccessControlEvaluationService`.
    pub fn can_access(&self, user: Option<&AuthenticatedUser>, spec: &ProxySpec) -> bool {
        let access = &spec.access_control;

        if self.auth.has_authorization() && user.is_none() {
            // anonymous users may only access apps when authentication is disabled
            return false;
        }

        if access.has_strict_expression_access() {
            let expression = access.strict_expression.clone().unwrap_or_default();
            match self.resolver(user).boolean_expression(&expression) {
                Ok(true) => {}
                Ok(false) => return false,
                Err(error) => {
                    tracing::warn!(
                        "cannot evaluate access-strict-expression of {}: {error}",
                        spec.id
                    );
                    return false;
                }
            }
        }

        if access.is_open() {
            return true;
        }

        if let Some(user) = user {
            if access.groups().iter().any(|group| user.is_member_of(group)) {
                return true;
            }
            if access
                .users()
                .iter()
                .any(|allowed| self.username_equals(&user.id, allowed))
            {
                return true;
            }
        }

        if access.has_expression_access() {
            let expression = access.expression.clone().unwrap_or_default();
            return match self.resolver(user).boolean_expression(&expression) {
                Ok(value) => value,
                Err(error) => {
                    tracing::warn!("cannot evaluate access-expression of {}: {error}", spec.id);
                    false
                }
            };
        }

        false
    }

    /// Compares user names honouring `proxy.username-case-sensitive`.
    pub fn username_equals(&self, left: &str, right: &str) -> bool {
        if self.settings.proxy.username_case_sensitive() {
            left == right
        } else {
            left.eq_ignore_ascii_case(right)
        }
    }

    /// Whether the user is an administrator (`UserService.isAdmin`).
    pub fn is_admin(&self, user: Option<&AuthenticatedUser>) -> bool {
        if !self.auth.has_authorization() {
            return false;
        }
        let Some(user) = user else { return false };
        let proxy = &self.settings.proxy;
        proxy
            .admin_groups
            .values()
            .iter()
            .any(|group| user.is_member_of(group))
            || proxy
                .admin_users
                .values()
                .iter()
                .any(|admin| self.username_equals(&user.id, admin))
    }

    /// Maximum number of instances per app for this user (`ShinyProxySpecProvider.getMaxInstances`).
    /// Holds off the other starts of the same user until the guard is dropped, so that checking
    /// `max-instances` and creating the proxy are one step: otherwise parallel starts all pass the check.
    /// (Between servers of a Redis realm the check stays best effort, as it is in Java.)
    pub async fn lock_starts(&self, user_id: &str) -> tokio::sync::MutexGuard<'_, ()> {
        self.start_locks.of(user_id).lock().await
    }

    /// The client a request comes from (see [`ClientAddress`]).
    pub fn client_address(&self, request: &axum::extract::Request) -> ClientAddress {
        ClientAddress::of(request, self.settings.server.trusts_forward_headers())
    }

    /// Counts the start of an app for `proxy.max-app-starts-per-minute`; the error is how long to wait.
    ///
    /// Both the user and the client count: without authentication every new session is another user.
    pub fn count_start(
        &self,
        client: ClientAddress,
        user: &AuthenticatedUser,
    ) -> Result<(), std::time::Duration> {
        StartedBy::count(&self.starts, client, user)
    }

    /// Counts an issue report; the error is how long to wait.
    pub fn count_issue(
        &self,
        client: ClientAddress,
        user: &AuthenticatedUser,
    ) -> Result<(), std::time::Duration> {
        StartedBy::count(&self.issues, client, user)
    }

    /// Checks `max-instances` of an app for a user: the error is the limit that is reached. Call it while
    /// holding [`AppState::lock_starts`].
    pub fn check_max_instances(&self, user: &AuthenticatedUser, spec_id: &str) -> Result<(), i64> {
        let max_instances = self
            .max_instances(Some(user))
            .get(spec_id)
            .copied()
            .unwrap_or(1);
        if max_instances >= 0
            && self.proxies.user_proxies_by_spec(&user.id, spec_id).len() as i64 >= max_instances
        {
            return Err(max_instances);
        }
        Ok(())
    }

    pub fn max_instances(&self, user: Option<&AuthenticatedUser>) -> BTreeMap<String, i64> {
        let resolver = self.resolver(user);
        let default = self.settings.proxy.default_max_instances().to_string();
        let default = resolver
            .integer_expression(&default)
            .unwrap_or_else(|error| {
                tracing::warn!("cannot resolve proxy.default-max-instances: {error}");
                1
            });

        self.specs
            .specs()
            .iter()
            .map(|spec| {
                let configured = ShinyProxySpecProvider::extension(spec).max_instances;
                let value = match configured.original() {
                    Some(raw) => resolver.integer_expression(raw).unwrap_or_else(|error| {
                        tracing::warn!("cannot resolve max-instances of {}: {error}", spec.id);
                        default
                    }),
                    None => default,
                };
                (spec.id.clone(), value)
            })
            .collect()
    }
}

/// Reads a `file://` URL and returns it as a data URI.
fn inline_file_uri(uri: &str) -> Option<String> {
    let path = uri.trim_start_matches("file://");
    let mime = mime_guess::from_path(path).first();
    let Some(mime) = mime else {
        tracing::warn!("Cannot determine mimetype for resource: {uri}");
        return None;
    };
    match std::fs::read(path) {
        Ok(data) => {
            use base64::Engine;
            let encoded = base64::engine::general_purpose::STANDARD.encode(data);
            Some(format!("data:{mime};base64,{encoded}"))
        }
        Err(error) => {
            tracing::warn!("Failed to convert file URI to data URI: {uri} ({error})");
            None
        }
    }
}

/// The configured Grafana URL, without a trailing slash (`MonitoringService`).
pub fn grafana_url(settings: &Settings) -> Option<String> {
    settings
        .proxy
        .monitoring
        .grafana_url
        .as_deref()
        .map(|url| url.trim_end_matches('/').to_string())
        .filter(|url| !url.is_empty())
}

/// Who did something that is limited.
#[derive(Debug, PartialEq, Eq, Hash)]
enum StartedBy {
    Client(std::net::IpAddr),
    User(String),
}

impl StartedBy {
    fn count(
        throttle: &Throttle<StartedBy>,
        client: ClientAddress,
        user: &AuthenticatedUser,
    ) -> Result<(), std::time::Duration> {
        if let ClientAddress::Client(address) = client {
            throttle.count(StartedBy::Client(address))?;
        }
        throttle.count(StartedBy::User(user.id.clone()))
    }
}

/// A fixed set of locks, one picked per user: a lock per user would grow without bound (every visitor is a
/// user with `authentication: none`), and users that share a lock only wait for each other's checks.
struct StartLocks(Vec<tokio::sync::Mutex<()>>);

impl Default for StartLocks {
    fn default() -> Self {
        StartLocks((0..64).map(|_| tokio::sync::Mutex::new(())).collect())
    }
}

impl StartLocks {
    fn of(&self, user_id: &str) -> &tokio::sync::Mutex<()> {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        user_id.hash(&mut hasher);
        &self.0[hasher.finish() as usize % self.0.len()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use containerproxy::config::LoadOptions;

    async fn build_state(yaml: &str) -> AppState {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("application.yml");
        std::fs::write(&path, yaml).expect("write");
        let options = LoadOptions {
            args: vec![format!("--spring.config.location={}", path.display())],
            ..LoadOptions::default()
        };
        let (raw, mut settings) = crate::load_config(options).expect("config");
        // the unit tests have no container runtime, so they use the local backend
        if settings.proxy.container_backend.is_none() {
            settings.proxy.container_backend = Some("local".to_string());
        }
        AppState::new(raw, settings).await.expect("state")
    }

    #[tokio::test]
    async fn resolves_title_and_logo_expressions() {
        let state = build_state(
            "proxy:\n  title: 'Proxy of #{userId}'\n  logo-url: 'https://example.com/#{userId}.png'\n  authentication: simple\n  users:\n    - name: jack\n      password: pw\n  specs: []\n",
        ).await;
        let user = AuthenticatedUser::new("jack", vec![]);
        assert_eq!(state.resolve_title(Some(&user)), "Proxy of jack");
        assert_eq!(
            state.resolve_logo(Some(&user)).as_deref(),
            Some("https://example.com/jack.png")
        );
    }

    #[tokio::test]
    async fn inlines_file_logos_as_data_uris() {
        let directory = tempfile::tempdir().expect("temp dir");
        let logo = directory.path().join("logo.png");
        std::fs::write(&logo, b"\x89PNG\r\n\x1a\nfake").expect("write logo");
        let state = build_state(&format!(
            "proxy:\n  logo-url: 'file://{}'\n  authentication: none\n  specs: []\n",
            logo.display()
        ))
        .await;
        let resolved = state.resolve_logo(None).expect("logo");
        assert!(resolved.starts_with("data:image/png;base64,"), "{resolved}");
    }

    #[tokio::test]
    async fn evaluates_access_control() {
        let state = build_state(
            "proxy:\n  authentication: simple\n  username-case-sensitive: false\n  users:\n    - name: jack\n      password: pw\n      groups: scientists\n  specs:\n    - id: open\n      container-image: img\n    - id: by-group\n      container-image: img\n      access-groups: SCIENTISTS\n    - id: by-user\n      container-image: img\n      access-users: JACK\n    - id: by-expression\n      container-image: img\n      access-expression: \"#{userId == 'jack'}\"\n    - id: denied\n      container-image: img\n      access-groups: admins\n    - id: strict\n      container-image: img\n      access-groups: scientists\n      access-strict-expression: \"#{userId == 'jill'}\"\n",
        ).await;
        let user = AuthenticatedUser::new("jack", vec!["scientists".into()]);
        let accessible: Vec<&str> = state
            .specs
            .specs()
            .iter()
            .filter(|spec| state.can_access(Some(&user), spec))
            .map(|spec| spec.id.as_str())
            .collect();
        assert_eq!(accessible, ["open", "by-group", "by-user", "by-expression"]);
    }

    #[tokio::test]
    async fn anonymous_users_only_have_access_without_authentication() {
        let state = build_state("proxy:\n  authentication: none\n  specs:\n    - id: open\n      container-image: img\n").await;
        assert!(state.can_access(None, &state.specs.specs()[0]));

        let state = build_state(
            "proxy:\n  authentication: simple\n  users:\n    - name: jack\n      password: pw\n  specs:\n    - id: open\n      container-image: img\n",
        ).await;
        assert!(!state.can_access(None, &state.specs.specs()[0]));
    }

    #[tokio::test]
    async fn detects_administrators() {
        let state = build_state(
            "proxy:\n  authentication: simple\n  admin-groups: [ admins ]\n  admin-users: [ root ]\n  users:\n    - name: jack\n      password: pw\n  specs: []\n",
        ).await;
        assert!(state.is_admin(Some(&AuthenticatedUser::new("x", vec!["admins".into()]))));
        assert!(state.is_admin(Some(&AuthenticatedUser::new("root", vec![]))));
        assert!(!state.is_admin(Some(&AuthenticatedUser::new(
            "jack",
            vec!["scientists".into()]
        ))));
        assert!(!state.is_admin(None));

        // without authentication nobody is an administrator
        let state =
            build_state("proxy:\n  authentication: none\n  admin-users: [ root ]\n  specs: []\n")
                .await;
        assert!(!state.is_admin(Some(&AuthenticatedUser::new("root", vec![]))));
    }

    #[tokio::test]
    async fn resolves_max_instances_per_app() {
        let state = build_state(
            "proxy:\n  authentication: simple\n  default-max-instances: 2\n  users:\n    - name: jack\n      password: pw\n      groups: scientists\n  specs:\n    - id: default\n      container-image: img\n    - id: fixed\n      container-image: img\n      max-instances: 5\n    - id: expression\n      container-image: img\n      max-instances: \"#{groups.contains('SCIENTISTS') ? 10 : 1}\"\n",
        )
        .await;
        let user = AuthenticatedUser::new("jack", vec!["scientists".into()]);
        let instances = state.max_instances(Some(&user));
        assert_eq!(instances.get("default"), Some(&2));
        assert_eq!(instances.get("fixed"), Some(&5));
        assert_eq!(instances.get("expression"), Some(&10));
    }

    #[tokio::test]
    async fn builds_app_urls() {
        let state = build_state(
            "proxy:\n  authentication: none\n  specs:\n    - id: plain\n      container-image: img\n    - id: hidden\n      container-image: img\n      hide-navbar-on-main-page-link: true\n    - id: external\n      external-url: https://example.com/app\n",
        ).await;
        let urls: Vec<String> = state
            .specs
            .specs()
            .iter()
            .map(|spec| state.app_url(spec))
            .collect();
        assert_eq!(
            urls,
            [
                "/app/plain".to_string(),
                "/app/hidden?sp_hide_navbar=true".to_string(),
                "https://example.com/app".to_string()
            ]
        );
    }
}
