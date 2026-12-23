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

//! The data plane: proxying requests to the apps.
//!
//! In the Java implementation this is Undertow's `ProxyHandler` behind a `PathHandler` that Spring
//! dispatches into (`ProxyMappingManager`). Here the request handlers use [`resolve`] and [`http::forward`]
//! directly, which removes the need for the internal `/proxy_endpoint` paths and the 403 guard that
//! protects them.
//!
//! What has to behave exactly like Java:
//!
//! * request bodies and response bodies are streamed, never buffered (file uploads, downloads);
//! * WebSocket upgrades are tunnelled, with ShinyProxy injecting ping frames to detect activity;
//! * `X-Forwarded-Host` contains the host *including* a non-standard port;
//! * the app receives the configured `http-headers` plus `X-SP-UserId`/`X-SP-UserGroups`;
//! * cache headers follow `CacheHeadersMode`;
//! * when the app is gone, the JSON bodies `app_crashed` / `app_stopped_or_non_existent` are returned.

pub mod cache_headers;
pub mod http;
pub mod inject;
pub mod tunnels;
pub mod ws;

/// Marker put in the extensions of a response that came from an app.
///
/// The answers of the server itself carry the cache headers of Spring Security; the answers of an app keep
/// the headers the app chose (and whatever `proxy.default-cache-headers-mode` adds).
#[derive(Debug, Clone, Copy)]
pub struct AppAnswer;

use crate::model::proxy::{Proxy, ProxyStatus};

pub use http::{ForwardError, ForwardOptions};

/// Resolves the target of a request.
///
/// The sub path may start with the name of a port mapping, in which case the request goes to that mapping and
/// the name is removed from the path; otherwise the default mapping is used.
///
/// Only an app that is up has a target. In every other state its host port may belong to the container of
/// somebody else already: the port of a stopped app is given to the next one that starts.
pub fn resolve(proxy: &Proxy, sub_path: &str) -> Option<ResolvedTarget> {
    if proxy.status != ProxyStatus::Up {
        return None;
    }
    let trimmed = sub_path.trim_start_matches('/');
    let (mapping, rest) = match trimmed.split_once('/') {
        Some((first, rest)) if proxy.targets.contains_key(first) => (first, rest),
        // the whole sub path may be a mapping without a trailing slash
        _ if proxy.targets.contains_key(trimmed) => (trimmed, ""),
        _ => ("", trimmed),
    };
    Some(ResolvedTarget {
        target: proxy.targets.get(mapping)?.clone(),
        mapping: mapping.to_string(),
        path: rest.to_string(),
    })
}

/// The target a request is proxied to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTarget {
    /// Base URL of the app (including the target path of the mapping).
    pub target: String,
    /// Name of the mapping (`""` for the default mapping).
    pub mapping: String,
    /// Remaining path inside the app, without a leading slash.
    pub path: String,
}

impl ResolvedTarget {
    /// The URL of the request, including the query string.
    pub fn url(&self, query: Option<&str>) -> String {
        let mut url = format!("{}/{}", self.target.trim_end_matches('/'), self.path);
        if let Some(query) = query {
            if !query.is_empty() {
                url.push('?');
                url.push_str(query);
            }
        }
        url
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proxy_with_targets(targets: &[(&str, &str)]) -> Proxy {
        let mut proxy = Proxy::new("proxy-1", ProxyStatus::Up);
        for (mapping, target) in targets {
            proxy
                .targets
                .insert((*mapping).to_string(), (*target).to_string());
        }
        proxy
    }

    #[test]
    fn resolves_the_default_mapping() {
        let proxy = proxy_with_targets(&[("", "http://127.0.0.1:20000")]);

        let resolved = resolve(&proxy, "/").expect("resolved");
        assert_eq!(resolved.mapping, "");
        assert_eq!(resolved.path, "");
        assert_eq!(resolved.url(None), "http://127.0.0.1:20000/");

        let resolved = resolve(&proxy, "sub/page").expect("resolved");
        assert_eq!(resolved.path, "sub/page");
        assert_eq!(
            resolved.url(Some("a=1&b=2")),
            "http://127.0.0.1:20000/sub/page?a=1&b=2"
        );
    }

    #[test]
    fn resolves_named_mappings() {
        let proxy = proxy_with_targets(&[
            ("", "http://127.0.0.1:20000"),
            ("dashboard", "http://127.0.0.1:20001/dash"),
        ]);

        let resolved = resolve(&proxy, "dashboard/panel").expect("resolved");
        assert_eq!(resolved.mapping, "dashboard");
        assert_eq!(resolved.path, "panel");
        assert_eq!(resolved.url(None), "http://127.0.0.1:20001/dash/panel");

        // the mapping without a trailing slash
        let resolved = resolve(&proxy, "dashboard").expect("resolved");
        assert_eq!(resolved.mapping, "dashboard");
        assert_eq!(resolved.path, "");

        // unknown first segment goes to the app itself
        let resolved = resolve(&proxy, "dashboards/x").expect("resolved");
        assert_eq!(resolved.mapping, "");
        assert_eq!(resolved.path, "dashboards/x");
    }

    #[test]
    fn only_an_app_that_is_up_has_a_target() {
        let mut proxy = proxy_with_targets(&[("", "http://127.0.0.1:20000")]);
        assert!(resolve(&proxy, "/page").is_some());
        for status in [
            ProxyStatus::New,
            ProxyStatus::Pausing,
            ProxyStatus::Paused,
            ProxyStatus::Resuming,
            ProxyStatus::Stopping,
            ProxyStatus::Stopped,
        ] {
            proxy.status = status;
            assert!(resolve(&proxy, "/page").is_none(), "{status}");
        }
        assert!(resolve(&Proxy::new("no-targets", ProxyStatus::Up), "/").is_none());
    }
}

/// Counts the open WebSocket tunnels (`WebSocketCounterService`).
///
/// `/actuator/recyclable` reports the count, so that a deployment does not replace a server that still
/// has users connected to an app.
#[derive(Debug, Default)]
pub struct WebSocketCounter {
    open: std::sync::atomic::AtomicUsize,
}

impl WebSocketCounter {
    /// A counter without connections.
    pub fn new() -> Self {
        WebSocketCounter::default()
    }

    /// A tunnel was opened.
    pub fn opened(&self) {
        self.open.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// A tunnel was closed.
    pub fn closed(&self) {
        // never go below zero, even when a close is reported twice
        let _ = self.open.fetch_update(
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
            |current| Some(current.saturating_sub(1)),
        );
    }

    /// The number of open tunnels.
    pub fn count(&self) -> usize {
        self.open.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[cfg(test)]
mod counter_tests {
    use super::WebSocketCounter;

    #[test]
    fn counts_open_tunnels() {
        let counter = WebSocketCounter::new();
        assert_eq!(counter.count(), 0);
        counter.opened();
        counter.opened();
        assert_eq!(counter.count(), 2);
        counter.closed();
        assert_eq!(counter.count(), 1);
        counter.closed();
        counter.closed();
        assert_eq!(counter.count(), 0, "the count never goes below zero");
    }
}
