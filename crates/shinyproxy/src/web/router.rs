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

//! HTTP routes of the ShinyProxy user interface.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Query, Request, State};
use axum::http::{header, HeaderMap, StatusCode, Uri};
use axum::middleware::Next;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Form, Router};
use containerproxy::auth::{AuthError, AuthenticatedUser, LoginForm};
use containerproxy::spec::SpecProvider;
use containerproxy::util::for_log;
use containerproxy::web::security::{found, is_admin_path, is_public_path, no_cache_headers};
use containerproxy::web::session::SessionData;
use containerproxy::web::{assets, session};
use minijinja::Value as TemplateValue;
use tower_sessions::Session;

use super::model::{prepare_model, Page};
use super::protection::{is_app_path, too_many_requests, with_own_body, ClientAddress};
use super::state::AppState;

/// Builds the router of the ShinyProxy user interface.
///
/// Routes are registered with the context path as prefix (instead of using `Router::nest`, which
/// treats `/context` and `/context/` as different paths); the bare context path redirects to the
/// index page, exactly like the Java `IndexController` does for an empty servlet path.
pub fn router(state: Arc<AppState>) -> Router {
    let context = state.context_path();
    let path = |suffix: &str| format!("{context}{suffix}");

    let mut routes = Router::new()
        .route(&path("/"), get(index))
        // --- apps ---
        .route(&path("/app/{app}"), get(super::apps::app_page))
        .route(&path("/app/{app}/"), get(super::apps::app_page))
        .route(&path("/app/{app}/{*sub}"), get(super::apps::app_page))
        .route(&path("/app_i/{app}/{instance}"), get(super::apps::app_page))
        .route(
            &path("/app_i/{app}/{instance}/"),
            get(super::apps::app_page),
        )
        .route(
            &path("/app_i/{app}/{instance}/{*sub}"),
            get(super::apps::app_page),
        )
        .route(
            &path("/app_i/{app}/{instance}"),
            post(super::apps::start_app),
        )
        .route(&path("/app_proxy/{target}"), any(super::apps::app_proxy))
        .route(&path("/app_proxy/{target}/"), any(super::apps::app_proxy))
        .route(
            &path("/app_proxy/{target}/{*rest}"),
            any(super::apps::app_proxy),
        )
        .route(
            &path("/heartbeat/{proxy}"),
            get(super::apps::heartbeat_info).post(super::apps::heartbeat),
        )
        // apps that are embedded elsewhere: started on demand and proxied directly
        .route(&path("/app_direct/{app}"), any(super::apps::app_direct))
        .route(&path("/app_direct/{app}/"), any(super::apps::app_direct))
        .route(
            &path("/app_direct/{app}/{*rest}"),
            any(super::apps::app_direct),
        )
        .route(
            &path("/app_direct_i/{app}/{instance}"),
            any(super::apps::app_direct),
        )
        .route(
            &path("/app_direct_i/{app}/{instance}/"),
            any(super::apps::app_direct),
        )
        .route(
            &path("/app_direct_i/{app}/{instance}/{*rest}"),
            any(super::apps::app_direct),
        )
        .route(&path("/api/route/{target}"), any(super::apps::api_route))
        .route(&path("/api/route/{target}/"), any(super::apps::api_route))
        .route(
            &path("/api/route/{target}/{*rest}"),
            any(super::apps::api_route),
        )
        // --- api ---
        .route(&path("/api/proxyspec"), get(super::api::proxy_specs))
        .route(&path("/api/proxyspec/{spec}"), get(super::api::proxy_spec))
        .route(&path("/api/proxy"), get(super::api::proxies))
        .route(
            &path("/api/proxy/{proxy}"),
            get(super::api::proxy).post(super::apps::start_proxy_api),
        )
        .route(
            &path("/api/proxy/{proxy}/status"),
            get(super::api::proxy_status).put(super::api::change_proxy_status),
        )
        .route(
            &path("/api/proxy/{proxy}/userId"),
            axum::routing::put(super::api::change_proxy_user_id),
        )
        .route(
            &path("/api/proxy/{proxy}/details"),
            get(super::api::proxy_details),
        )
        .route(
            &path("/admin/delegate-proxy"),
            axum::routing::delete(super::api::remove_delegate_proxies),
        )
        // OpenID Connect: the login page sends the user to the provider, which sends them back to the
        // callback (the same paths as the Java implementation, so existing client registrations work)
        .route(
            &path(containerproxy::auth::openid::AUTHORIZATION_PATH),
            get(super::oidc::start_authorization),
        )
        .route(
            &path(containerproxy::auth::openid::CALLBACK_PATH),
            get(super::oidc::callback),
        )
        .route(&path("/refresh-openid"), get(super::oidc::refresh_openid))
        .route(&path("/issue"), post(super::issue::report_issue))
        .route(&path("/v3/api-docs"), get(super::openapi::api_docs))
        .route(
            &path("/swagger-ui/index.html"),
            get(super::openapi::swagger_ui),
        )
        // the Grafana proxy (administrators only, enforced by is_admin_path)
        .route(&path("/grafana"), any(super::monitoring::grafana))
        .route(&path("/grafana/"), any(super::monitoring::grafana))
        .route(&path("/grafana/{*rest}"), any(super::monitoring::grafana))
        .route(&path("/admin"), get(super::admin::admin_page))
        .route(&path("/admin/about"), get(super::admin::about_page))
        .route(&path("/admin/data"), get(super::api::admin_data))
        .route(&path("/login"), get(login_page).post(login_submit))
        .route(&path("/logout"), get(logout).post(logout))
        .route(&path("/logout-success"), get(logout_success))
        .route(&path("/auth-success"), get(auth_success))
        .route(&path("/auth-error"), get(auth_error))
        .route(&path("/app-access-denied"), get(app_access_denied))
        .route(&path("/error"), get(error_page))
        .route(&path("/favicon.ico"), get(favicon))
        // the catch-all serves the embedded assets and the instance-id prefixed favicon
        .route(&path("/{*path}"), get(static_asset));

    if !context.is_empty() {
        routes = routes.route(&context, get(redirect_to_index));
    }

    routes
        .fallback(not_found)
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            authorize,
        ))
        // runs before authorization, so that no request is served while apps are being recovered
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            app_recovery_filter,
        ))
        .layer(axum::middleware::from_fn(ms_office_filter))
        // the first check of every request, as Spring's firewall is
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            request_firewall,
        ))
        .with_state(state)
}

/// Answers requests of Microsoft Office with an empty page (`UserAgentFilter`): Office opens a link to
/// check it first, and following the login redirects there would sign the user in to (or out of) the
/// session of Office instead of the browser.
async fn ms_office_filter(request: Request, next: Next) -> Response {
    let from_office = request
        .headers()
        .get(header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|agent| agent.contains("ms-office"));
    if from_office {
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/html;charset=UTF-8")],
            "",
        )
            .into_response();
    }
    next.run(request).await
}

/// Refuses the requests Spring Security's `StrictHttpFirewall` refuses (encoded slashes, `..` segments,
/// ...), with the answer of the Java `ErrorController` for a `RequestRejectedException`.
async fn request_firewall(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    let Some(reason) = containerproxy::web::firewall::rejection(request.uri().path()) else {
        return next.run(request).await;
    };
    tracing::debug!(
        "Request rejected: {reason} [path: {}]",
        request.uri().path()
    );

    // this runs outside of the layer that turns the document into a page
    if accepts_html(request.headers()) {
        error_html(&state, StatusCode::BAD_REQUEST)
    } else {
        error_answer(StatusCode::BAD_REQUEST)
    }
}

/// Paths `CustomHeaderAuthenticationFilter` does not authenticate (the logout page and the styles).
fn is_custom_header_exempt(path: &str) -> bool {
    path == "/logout-success" || path.starts_with("/webjars/") || path.starts_with("/css/")
}

/// Longest URL that is remembered to return to after logging in.
const MAX_SAVED_URL: usize = 2048;

/// Answers 503 with `startup.html` while app recovery is running (`AppRecoveryFilter`).
///
/// Requests to `/actuator` are let through, so that the probes of an orchestrator keep working.
async fn app_recovery_filter(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    if state.recovery.is_ready() {
        return next.run(request).await;
    }

    let path = strip_context_path(&state, request.uri().path());
    if path.starts_with("/actuator") {
        return next.run(request).await;
    }

    let html = state
        .templates
        .render(
            "startup.html",
            TemplateValue::from_serialize(serde_json::json!({
                "application_name": state.settings.application_name(),
            })),
        )
        .unwrap_or_else(|error| {
            tracing::error!("cannot render startup.html: {error}");
            format!(
                "{} is starting up, check back in a few seconds.\n",
                state.settings.application_name()
            )
        });
    (StatusCode::SERVICE_UNAVAILABLE, Html(html)).into_response()
}

/// Redirects `/{context-path}` to `/{context-path}/`.
async fn redirect_to_index(State(state): State<Arc<AppState>>) -> Response {
    found(state.context_path_with_slash())
}

/// The current user of a request, resolved from the session.
#[derive(Debug, Clone, Default)]
pub struct CurrentUser(pub Option<AuthenticatedUser>);

/// Marks a request whose `Authorization` header carries the credentials the user authenticated with at
/// ShinyProxy; the header is then not forwarded to the apps.
#[derive(Debug, Clone, Copy)]
pub struct CredentialsInHeader;

/// Everything around a request: who may do it, its body, and the page for an error.
///
/// One layer instead of three, because every layer costs a request to an app a few microseconds.
async fn authorize(
    State(state): State<Arc<AppState>>,
    session: Session,
    request: Request,
    next: Next,
) -> Response {
    let html = accepts_html(request.headers());
    let response = authorized(&state, session, request, next).await;
    error_pages(&state, html, response)
}

/// Checks the access to a path, mirroring the matcher order of the Java `WebSecurityConfig`, and handles it.
async fn authorized(
    state: &Arc<AppState>,
    session: Session,
    mut request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path().to_string();
    let path = strip_context_path(state, &path);

    let mut data = SessionData::load(&session).await;

    // the `none` backend gives every session its own anonymous user, from a random id stored in the session
    // (`NoAuthenticationBackend` uses a random UUID). It must not be derived from the session id: a new
    // session has no id until it is saved, so every new visitor would become the same user and see, use
    // and stop the apps of all the others.
    if data.user.is_none() && !state.auth.has_authorization() {
        if let Some(user) = state.auth.anonymous_user(&uuid::Uuid::new_v4().to_string()) {
            data.user = Some(user);
            data.store(&session).await;
        }
    }

    // bearer tokens (`proxy.oauth2.*`): API clients authenticate per request, without a session
    let mut credentials_in_header = false;
    if data.user.is_none() {
        if let (Some(authenticator), Some(token)) = (
            state.bearer.as_ref(),
            containerproxy::auth::bearer::bearer_token(request.headers()),
        ) {
            if let Some(user) = authenticator.authenticate(token).await {
                tracing::debug!(
                    "Request authenticated with a bearer token [user: {}]",
                    user.id
                );
                data.user = Some(user);
                credentials_in_header = true;
            }
        }
    }

    // HTTP Basic (`http.httpBasic(...)` of `WebSecurityConfig`): API clients of the backends with a login
    // form send their credentials with every request; like Spring Security 6 the result is kept for this
    // request only, not in the session
    // (not on the public paths, which need no user: checking a password is expensive)
    let client = state.client_address(&request);
    request.extensions_mut().insert(client);
    if data.user.is_none()
        && state.auth.uses_login_form()
        && !is_public_path(&path, &state.identifiers.instance_id)
    {
        if let Some(credentials) = containerproxy::auth::basic_credentials(request.headers()) {
            let attempt = match state.logins.attempt(client, &credentials.username) {
                Ok(attempt) => attempt,
                Err(wait) => return too_many_requests(wait),
            };
            match state.auth.authenticate_async(&credentials).await {
                Ok(user) => {
                    attempt.succeeded();
                    tracing::debug!("Request authenticated with HTTP Basic [user: {}]", user.id);
                    data.user = Some(user);
                    credentials_in_header = true;
                }
                Err(error) => {
                    tracing::info!(
                        "Authentication failure [user: {}] [error: {error}]",
                        for_log(&credentials.username)
                    );
                    state.proxies.events().publish(
                        containerproxy::events::Event::AuthenticationFailed {
                            user_id: credentials.username.clone(),
                        },
                    );
                }
            }
        }
    }

    // header based authentication (`custom-header`): the reverse proxy in front of ShinyProxy decides who
    // the user is on every request, like `CustomHeaderAuthenticationFilter`. A request without the header
    // is not authenticated (the session cookie alone must not be enough to get past the proxy), and a
    // header naming somebody else than the user of the session is refused.
    if state.auth.authenticates_with_headers() && !is_custom_header_exempt(&path) {
        match state.auth.user_from_headers(request.headers()) {
            None => {
                if let Some(existing) = data.user.take() {
                    tracing::warn!(
                        "Authentication failed: missing username header [user: {}]",
                        existing.id
                    );
                }
            }
            Some(user) => match data.user.as_ref() {
                Some(existing) if existing.id != user.id => {
                    tracing::warn!(
                        "Authentication failed: Username in header '{}' does not match existing session '{}'",
                        user.id,
                        existing.id
                    );
                    data.user = None;
                }
                Some(existing) if existing == &user => {}
                existing => {
                    if existing.is_none() {
                        tracing::info!("User logged in [user: {}]", user.id);
                        state.proxies.events().publish(
                            containerproxy::events::Event::UserLoggedIn {
                                user_id: user.id.clone(),
                            },
                        );
                    }
                    data.user = Some(user);
                    data.store(&session).await;
                }
            },
        }
    }

    // the access token of an OpenID Connect session is refreshed on the pages the Java filter matches
    if data.user.is_some()
        && state.openid.is_some()
        && refreshes_openid(&path)
        && !super::oidc::refresh_if_needed(state, &session, &mut data).await
    {
        data.user = None;
        data.store(&session).await;
        let _ = session.flush().await;
        return found(&format!(
            "{}login?error=expired",
            state.context_path_with_slash()
        ))
        .into_response();
    }

    // using a session keeps it alive: Spring Session writes `lastAccessedTime` on every request, while
    // `tower-sessions` only moves the expiry when the session is *modified*. Without this, a user that is
    // active for longer than `spring.session.timeout` would suddenly be logged out (found by the soak run).
    keep_session_alive(state, &session).await;

    let user = data.user.clone();
    // the session service counts the users that are logged in (`absolute_users_logged_in`) and those that
    // used their session in the last minute; with Redis sessions the counts are scanned from Redis instead
    if let Some(user) = &user {
        state
            .sessions
            .touch(&session::session_id(&session), &user.id);
    }
    request.extensions_mut().insert(CurrentUser(user.clone()));
    if credentials_in_header {
        request.extensions_mut().insert(CredentialsInHeader);
    }

    if !is_public_path(&path, &state.identifiers.instance_id) {
        if state.auth.has_authorization() && user.is_none() {
            // only the API paths answer with the document; every other path redirects to the login page,
            // whatever the request asked for (verified against the Java implementation)
            let mut answer = if needs_authentication_answer(&path) {
                // `AuthenticationRequiredFilter`: the API paths answer 410 with this exact document, which
                // the browser code of the app page recognises to reload the page
                (
                    StatusCode::GONE,
                    axum::Json(serde_json::json!({
                        "status": "fail",
                        "data": "shinyproxy_authentication_required"
                    })),
                )
                    .into_response()
            } else {
                // remember where the user wanted to go, like the Java saved-request handling; the
                // session itself is always created, exactly as Spring does for every request
                let mut data = data.clone();
                // (a long URL is not remembered: anybody can make the server store it, without logging in)
                if is_saveable_request(&request) && request.uri().to_string().len() <= MAX_SAVED_URL
                {
                    data.auth_success_url = Some(request.uri().to_string());
                }
                data.store(&session).await;
                found(&format!(
                    "{}{}",
                    state.context_path_with_slash(),
                    state.auth.login_redirect()
                ))
            };
            add_headers(state, &path, &mut answer);
            return answer;
        }
        if is_admin_path(&path) && !state.is_admin(user.as_ref()) {
            // Spring's access denied handler forwards to the `ErrorController`, except on the paths of
            // `AuthenticationRequiredFilter`, which turns *any* access denial into the document that makes the
            // browser code log the user in again (`/admin/data` is such a path)
            let mut answer = if needs_authentication_answer(&path) {
                (
                    StatusCode::GONE,
                    axum::Json(serde_json::json!({
                        "status": "fail",
                        "data": "shinyproxy_authentication_required"
                    })),
                )
                    .into_response()
            } else {
                error_answer(StatusCode::FORBIDDEN)
            };
            add_headers(state, &path, &mut answer);
            return answer;
        }
    }

    let mut response = if is_app_path(&path) {
        next.run(request).await
    } else {
        with_own_body(request, next).await
    };
    add_headers(state, &path, &mut response);
    response
}

/// Adds the security and cache headers to an answer of the server itself.
fn add_headers(state: &AppState, _path: &str, response: &mut Response) {
    // an answer that came from an app keeps its own cache headers
    let from_app = response
        .extensions()
        .get::<containerproxy::dataplane::AppAnswer>()
        .is_some();
    let headers = response.headers_mut();
    for (name, value) in state.security_headers.headers() {
        headers.insert(name.clone(), value.clone());
    }
    // Spring Security adds the cache headers to every answer of the server itself; the answers of an app
    // keep the headers the app chose (`/app_proxy` and `/api/route` set them per the cache headers mode)
    if !from_app {
        for (name, value) in no_cache_headers() {
            headers.entry(name).or_insert(value);
        }
    }
}

/// Moves the expiry of the session forward, because the session is being used.
///
/// Spring Session writes the last access time of a session on every request, so a session that is used never
/// expires; `tower-sessions` only moves the expiry when a handler changes the session. Setting the expiry
/// marks the session as modified, so the store keeps it alive for another `spring.session.timeout`.
async fn keep_session_alive(state: &AppState, session: &Session) {
    let timeout = state.settings.session_timeout();
    let Ok(as_duration) = time::Duration::try_from(timeout) else {
        return;
    };
    // writing the session on every request costs a serialisation (and a Redis round trip in a high
    // availability setup), so the expiry is moved at most every quarter of the timeout
    let id = session.id().map(|id| id.to_string());
    let Some(id) = id else {
        session.set_expiry(Some(tower_sessions::Expiry::OnInactivity(as_duration)));
        return;
    };
    if state.sessions.should_refresh_expiry(&id, timeout) {
        session.set_expiry(Some(tower_sessions::Expiry::OnInactivity(as_duration)));
    }
}

/// Whether an unauthenticated request to this path is answered with the API document instead of a redirect
/// to the login page (`AuthenticationRequiredFilter.REQUEST_MATCHER`).
fn needs_authentication_answer(path: &str) -> bool {
    // `/x/**` also matches `/x`, `/x/*` is exactly one more segment
    let below = |prefix: &str| {
        path.strip_prefix(prefix)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    };
    below("/app_proxy")
        || below("/api")
        || path
            .strip_prefix("/heartbeat/")
            .is_some_and(|id| !id.is_empty() && !id.contains('/'))
        || path == "/admin/data"
        || path == "/issue"
}

/// Whether the access token is refreshed for this path (`OpenIdReAuthorizeFilter.REQUEST_MATCHER`).
fn refreshes_openid(path: &str) -> bool {
    path == "/"
        || path == "/refresh-openid"
        || path.starts_with("/app/")
        || path.starts_with("/app_i/")
}

/// Whether a request may be remembered as the page to open after logging in.
///
/// Mirrors the default request matcher of Spring Security's request cache
/// (`RequestCacheConfigurer.createDefaultSavedRequestMatcher`): only `GET` requests that ask for HTML
/// (an `Accept` header that favours `text/html`, not `*/*`) and that are not `XMLHttpRequest` are saved.
/// Without this, background requests of the browser (such as Chrome's
/// `/.well-known/appspecific/com.chrome.devtools.json`) would become the page shown after login.
fn is_saveable_request(request: &Request) -> bool {
    if request.method() != axum::http::Method::GET {
        return false;
    }
    let headers = request.headers();
    if headers
        .get("x-requested-with")
        .is_some_and(|value| value == "XMLHttpRequest")
    {
        return false;
    }
    headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|accept| {
            accept
                .split(',')
                .map(|media_type| media_type.split(';').next().unwrap_or("").trim())
                .any(|media_type| media_type == "text/html")
        })
}

/// Whether a client asks for a page: `*/*` alone does not count, as in Spring.
fn accepts_html(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|accept| accept.contains("text/html"))
}

fn strip_context_path(state: &AppState, path: &str) -> String {
    let context = state.context_path();
    if context.is_empty() {
        return path.to_string();
    }
    match path.strip_prefix(&context) {
        Some("") => "/".to_string(),
        Some(rest) => rest.to_string(),
        None => path.to_string(),
    }
}

/// The index page (`IndexController`).
async fn index(
    State(state): State<Arc<AppState>>,
    axum::Extension(CurrentUser(user)): axum::Extension<CurrentUser>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let landing_page = state.settings.proxy.landing_page().to_string();
    let accessible: Vec<String> = state
        .specs
        .specs()
        .iter()
        .filter(|spec| state.can_access(user.as_ref(), spec))
        .map(|spec| spec.id.clone())
        .collect();

    // `landing-page` may point at another page, or ask for a redirect to an app
    match landing_page.as_str() {
        "/" => {}
        "FirstApp" => {
            if let Some(first) = accessible.first() {
                return found(&format!("{}app/{first}", state.context_path_with_slash()))
                    .into_response();
            }
        }
        "SingleApp" => {
            if accessible.len() == 1 {
                return found(&format!(
                    "{}app/{}",
                    state.context_path_with_slash(),
                    accessible[0]
                ))
                .into_response();
            }
        }
        other => {
            let target = format!(
                "{}{}",
                state.context_path_with_slash(),
                other.trim_start_matches('/')
            );
            return found(&target);
        }
    }

    let hide_navbar = query.get("sp_hide_navbar").map(String::as_str) == Some("true");
    let model = prepare_model(&state, Page::Index, user.as_ref(), hide_navbar);
    render(&state, "index.html", model)
}

/// The login page (`AuthController.login`).
async fn login_page(
    State(state): State<Arc<AppState>>,
    session: Session,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if state.auth.name() == containerproxy::auth::openid::NAME {
        // the Java login page redirects to the provider
        return found(&format!(
            "{}{}",
            state.context_path(),
            containerproxy::auth::openid::AUTHORIZATION_PATH
        ))
        .into_response();
    }
    if !state.auth.uses_login_form() {
        return found(state.context_path_with_slash());
    }

    let mut data = SessionData::load(&session).await;
    let token = data.csrf_token(&session).await;

    let error = match query.get("error").map(String::as_str) {
        Some("expired") => Some("Your session has expired, please try again".to_string()),
        Some("throttled") => {
            Some("Too many failed attempts, please try again in a few minutes".to_string())
        }
        Some(_) => Some("Invalid user name or password".to_string()),
        None => None,
    };

    let mut model = serde_json::Map::new();
    model.insert("title".into(), serde_json::json!(state.resolve_title(None)));
    model.insert(
        "application_name".into(),
        serde_json::json!(state.settings.application_name()),
    );
    model.insert(
        "contextPath".into(),
        serde_json::json!(state.context_path_with_slash()),
    );
    model.insert(
        "bootstrapCss".into(),
        serde_json::json!("/css/bootstrap.css"),
    );
    model.insert("bootstrapJs".into(), serde_json::json!("/js/bootstrap.js"));
    model.insert(
        "jqueryJs".into(),
        serde_json::json!("/webjars/jquery/3.7.1/jquery.min.js"),
    );
    model.insert(
        "fontAwesomeCss".into(),
        serde_json::json!("/webjars/fontawesome/4.7.0/css/font-awesome.min.css"),
    );
    model.insert("csrfToken".into(), serde_json::json!(token));
    model.insert("csrfParameterName".into(), serde_json::json!("_csrf"));
    model.insert("error".into(), serde_json::json!(error));

    render(&state, "login.html", model)
}

/// Handles the login form (Spring's `formLogin`).
async fn login_submit(
    State(state): State<Arc<AppState>>,
    axum::Extension(client): axum::Extension<ClientAddress>,
    session: Session,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let context_path = state.context_path_with_slash();
    let mut data = SessionData::load(&session).await;

    // CSRF check, with the same redirect as the Java implementation when the token is missing/expired
    let token = form.get("_csrf").map(String::as_str).unwrap_or_default();
    if !data.csrf_token_matches(token) {
        return found(&format!("{context_path}login?error=expired"));
    }

    let credentials = LoginForm {
        username: form.get("username").cloned().unwrap_or_default(),
        password: form.get("password").cloned().unwrap_or_default(),
    };

    let attempt = match state.logins.attempt(client, &credentials.username) {
        Ok(attempt) => attempt,
        Err(wait) => {
            tracing::warn!(
                "Too many failed logins [user: {}] [client: {client:?}]",
                for_log(&credentials.username)
            );
            if accepts_html(&headers) {
                return found(&format!("{context_path}login?error=throttled"));
            }
            return too_many_requests(wait);
        }
    };
    match state.auth.authenticate_async(&credentials).await {
        Ok(user) => {
            attempt.succeeded();
            tracing::info!("User logged in [user: {}]", user.id);
            state
                .proxies
                .events()
                .publish(containerproxy::events::Event::UserLoggedIn {
                    user_id: user.id.clone(),
                });
            // a new session id after login prevents session fixation
            let _ = session.cycle_id().await;
            let target = data
                .auth_success_url
                .clone()
                .unwrap_or_else(|| context_path.to_string());
            data.user = Some(user);
            data.csrf_token = None;
            data.auth_success_url = None;
            data.user_initiated_logout = false;
            data.store(&session).await;
            found(&format!(
                "{context_path}auth-success?continue={}",
                urlencode(&target)
            ))
            .into_response()
        }
        Err(AuthError::NoFormLogin) => found(context_path),
        Err(error) => {
            tracing::info!(
                "Authentication failure [user: {}] [error: {error}]",
                for_log(&credentials.username)
            );
            state
                .proxies
                .events()
                .publish(containerproxy::events::Event::AuthenticationFailed {
                    user_id: credentials.username.clone(),
                });
            found(&format!("{context_path}login?error=true"))
        }
    }
}

/// Logs the user out (`UserService.logout` + Spring's logout handler).
async fn logout(State(state): State<Arc<AppState>>, session: Session) -> Response {
    let data = SessionData::load(&session).await;
    if let Some(user) = &data.user {
        tracing::info!("User logged out [user: {}]", user.id);
        state
            .proxies
            .events()
            .publish(containerproxy::events::Event::UserLoggedOut {
                user_id: user.id.clone(),
                expired: false,
            });

        // the apps of the user are stopped when they say so, in the background so that the browser is not
        // kept waiting
        state.stop_apps_on_logout(&user.id);
    }
    let mut data = data;
    let logged_out = data.user.take();
    data.user_initiated_logout = true;
    let session_id = session::session_id(&session);
    state.sessions.forget(&session_id);
    // the WebSockets this browser opened end with its session, also those of apps that keep running
    state
        .proxies
        .tunnels()
        .end(&containerproxy::dataplane::tunnels::Owner::Session(
            session_id,
        ));
    data.store(&session).await;
    let _ = session.flush().await;

    // where a user lands after signing out depends on the authentication backend (`/login` by default,
    // `/logout-success` for header based authentication and the provider for OpenID Connect)
    let mut target = state.auth.logout_success_url();
    // the URL may use expressions about the user who logged out (the OpenID logout handler of Java
    // evaluates it, typically for `id_token_hint=#{oidcUser.idToken.tokenValue}`)
    if let Some(user) = logged_out.as_ref().filter(|_| target.contains("#{")) {
        use containerproxy::model::spel_field::SpecResolver;
        match state.resolver(Some(user)).string(&target) {
            Ok(resolved) => target = resolved,
            Err(error) => tracing::warn!("cannot evaluate the logout URL: {error}"),
        }
    }
    let target = if target.starts_with("http://") || target.starts_with("https://") {
        target
    } else {
        format!(
            "{}{}",
            state.context_path_with_slash(),
            target.trim_start_matches('/')
        )
    };
    found(&target)
}

/// The page shown after a successful authentication, which redirects to the requested page.
async fn auth_success(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let target = query
        .get("continue")
        .cloned()
        .unwrap_or_else(|| state.context_path_with_slash().to_string());
    // only local redirects are allowed (no open redirect)
    let target = if target.starts_with('/') && !target.starts_with("//") {
        target
    } else {
        state.context_path_with_slash().to_string()
    };
    // the page redirects with `new URL(...)`, which needs an absolute URL; the Java implementation puts
    // an absolute URL in the model as well (ServletUriComponentsBuilder.fromCurrentContextPath())
    let url = containerproxy::web::security::absolute_url(&headers, &target);
    let mut model = serde_json::Map::new();
    model.insert("title".into(), serde_json::json!(state.resolve_title(None)));
    model.insert("url".into(), serde_json::json!(url));
    render(&state, "auth-success.html", model)
}

async fn logout_success(State(state): State<Arc<AppState>>) -> Response {
    let mut model = serde_json::Map::new();
    model.insert("title".into(), serde_json::json!(state.resolve_title(None)));
    model.insert(
        "contextPath".into(),
        serde_json::json!(state.context_path_with_slash()),
    );
    render(&state, "logout-success.html", model)
}

async fn auth_error(State(state): State<Arc<AppState>>) -> Response {
    let mut model = serde_json::Map::new();
    model.insert("title".into(), serde_json::json!(state.resolve_title(None)));
    model.insert(
        "application_name".into(),
        serde_json::json!(state.settings.application_name()),
    );
    model.insert(
        "contextPath".into(),
        serde_json::json!(state.context_path_with_slash()),
    );
    model.insert(
        "mainPage".into(),
        serde_json::json!(state.context_path_with_slash()),
    );
    render(&state, "auth-error.html", model)
}

async fn app_access_denied(State(state): State<Arc<AppState>>) -> Response {
    let mut model = serde_json::Map::new();
    model.insert("title".into(), serde_json::json!(state.resolve_title(None)));
    model.insert(
        "contextPath".into(),
        serde_json::json!(state.context_path_with_slash()),
    );
    model.insert(
        "resourcePrefix".into(),
        serde_json::json!(format!(
            "{}{}",
            state.context_path_with_slash().trim_end_matches('/'),
            format_args!("/{}", state.identifiers.instance_id)
        )),
    );
    // with status 200, as in Java: it is a page to redirect to, not the answer of a denied request
    render(&state, "app-access-denied.html", model)
}

/// `GET /error`, opened directly: there is no error to show, so this is the generic document. Java answers a
/// browser with status 200 here.
async fn error_page(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let status = StatusCode::INTERNAL_SERVER_ERROR;
    if accepts_html(&headers) {
        return error_html(&state, status);
    }
    error_answer(status)
}

/// `GET /favicon.ico` and `GET /{instanceId}/favicon` (`FaviconController`).
async fn favicon(State(state): State<Arc<AppState>>) -> Response {
    serve_favicon(&state, None, None)
}

/// Serves the favicon of ShinyProxy or of one app (`/{instanceId}/favicon/{specId}`).
///
/// Per-app favicons fall back to the configured default; an unknown or inaccessible app gives 403 and a
/// missing favicon gives 404 without a body (so that browsers do not log a JSON parse error), which is
/// what the Java `FaviconController` does.
fn serve_favicon(
    state: &AppState,
    spec_id: Option<&str>,
    user: Option<&AuthenticatedUser>,
) -> Response {
    let mut path = state.settings.proxy.favicon_path.clone();

    if let Some(spec_id) = spec_id {
        let Some(spec) = state.specs.spec(spec_id) else {
            return StatusCode::FORBIDDEN.into_response();
        };
        if !state.can_access(user, spec) {
            return StatusCode::FORBIDDEN.into_response();
        }
        if let Some(spec_favicon) = &spec.favicon_path {
            path = Some(spec_favicon.clone());
        }
    }

    let Some(path) = path else {
        // ShinyProxy has no built-in favicon
        return StatusCode::NOT_FOUND.into_response();
    };

    match std::fs::read(&path) {
        Ok(data) => (
            [
                (
                    header::CONTENT_TYPE,
                    mime_guess::from_path(&path)
                        .first_or_octet_stream()
                        .to_string(),
                ),
                (header::CACHE_CONTROL, "max-age=86400".to_string()),
            ],
            data,
        )
            .into_response(),
        Err(error) => {
            tracing::warn!("Error while reading favicon {path}: {error}");
            StatusCode::NOT_FOUND.into_response()
        }
    }
}

/// Serves embedded assets, both with and without the instance id prefix, and the favicon.
async fn static_asset(
    State(state): State<Arc<AppState>>,
    axum::Extension(CurrentUser(user)): axum::Extension<CurrentUser>,
    uri: Uri,
) -> Response {
    let path = strip_context_path(&state, uri.path());
    let prefix = format!("/{}/", state.identifiers.instance_id);
    let (path, cacheable) = match path.strip_prefix(&prefix) {
        Some(rest) => (format!("/{rest}"), true),
        None => (path, false),
    };
    if path == "/favicon" || path == "/favicon.ico" {
        return serve_favicon(&state, None, user.as_ref());
    }
    if let Some(spec_id) = path.strip_prefix("/favicon/") {
        return serve_favicon(&state, Some(spec_id), user.as_ref());
    }
    // the static files of a custom template directory
    if let (Some(relative), Some(template_path)) = (
        path.strip_prefix("/assets/"),
        state.templates.template_path(),
    ) {
        return assets::serve_template_asset(template_path, relative).await;
    }
    if !assets::exists(&path) {
        return not_found().await;
    }
    assets::serve(&path, cacheable)
}

/// The answer for a path that does not exist.
async fn not_found() -> Response {
    error_answer(StatusCode::NOT_FOUND)
}

/// Marks an answer of the `ErrorController`: a browser gets a page instead of this document.
#[derive(Debug, Clone, Copy)]
struct ErrorAnswer;

/// The document of the `ErrorController` for a status; [`error_pages`] turns it into a page for a browser.
pub(crate) fn error_answer(status: StatusCode) -> Response {
    let (kind, data) = match status {
        StatusCode::NOT_FOUND => ("error", "not found"),
        StatusCode::FORBIDDEN => ("fail", "forbidden"),
        StatusCode::BAD_REQUEST => ("fail", "bad request"),
        StatusCode::METHOD_NOT_ALLOWED => ("fail", "method not allowed"),
        _ => ("error", "unrecoverable error"),
    };
    let mut response = (
        status,
        axum::Json(serde_json::json!({"status": kind, "data": data})),
    )
        .into_response();
    response.extensions_mut().insert(ErrorAnswer);
    response
}

/// The page of the `ErrorController` for a status.
fn error_html(state: &AppState, status: StatusCode) -> Response {
    let (short_error, description) = match status {
        StatusCode::NOT_FOUND => ("Not found", "The requested page was not found"),
        StatusCode::FORBIDDEN => ("Forbidden", "You do not have access to this page"),
        StatusCode::BAD_REQUEST => ("Bad Request", "You are not allowed to send this request."),
        StatusCode::METHOD_NOT_ALLOWED => ("Method not allowed", ""),
        _ => ("ShinyProxy experienced an unrecoverable error.", ""),
    };
    let mut model = serde_json::Map::new();
    for (key, value) in [
        ("title", state.resolve_title(None).as_str()),
        ("shortError", short_error),
        ("description", description),
        ("mainPage", state.context_path_with_slash()),
        ("contextPath", state.context_path_with_slash()),
    ] {
        model.insert(key.into(), serde_json::json!(value));
    }
    (status, render_html(state, "error.html", model)).into_response()
}

/// Shows the errors of the server itself as a page to a browser (`ErrorController`, which has one handler that
/// produces `text/html` and one that produces `application/json`; a client that accepts anything gets the
/// document). The answers of the API and of the apps are never touched.
fn error_pages(state: &AppState, html: bool, response: Response) -> Response {
    let extensions = response.extensions();
    let marked = extensions.get::<ErrorAnswer>().is_some();
    // the router answers a wrong method itself, without a body
    let wrong_method = response.status() == StatusCode::METHOD_NOT_ALLOWED
        && extensions
            .get::<containerproxy::dataplane::AppAnswer>()
            .is_none();
    if !(marked && html || wrong_method) {
        return response;
    }

    let status = response.status();
    let mut answer = if html {
        error_html(state, status)
    } else {
        error_answer(status)
    };
    // the headers the other layers added (security headers, the session cookie, `Allow`)
    for (name, value) in response.headers() {
        if name != header::CONTENT_TYPE && name != header::CONTENT_LENGTH {
            answer.headers_mut().insert(name.clone(), value.clone());
        }
    }
    answer
}

/// Renders a template as an answer of the server itself, which is never cached.
fn render(
    state: &AppState,
    template: &str,
    model: serde_json::Map<String, serde_json::Value>,
) -> Response {
    (no_cache_headers(), render_html(state, template, model)).into_response()
}

/// Renders a template, turning failures into a plain error response (and a log line).
fn render_html(
    state: &AppState,
    template: &str,
    model: serde_json::Map<String, serde_json::Value>,
) -> Response {
    let value = TemplateValue::from_serialize(serde_json::Value::Object(model));
    match state.templates.render(template, value) {
        Ok(html) => Html(html).into_response(),
        Err(error) => {
            tracing::error!("cannot render {template}: {error}");
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal server error\n").into_response()
        }
    }
}

pub(crate) fn urlencode(value: &str) -> String {
    use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
    // the unreserved characters of RFC 3986 are left alone, like Spring's UriUtils
    const UNRESERVED: &AsciiSet = &NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'_')
        .remove(b'.')
        .remove(b'~');
    utf8_percent_encode(value, UNRESERVED).to_string()
}
