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

//! In-memory stores (`proxy.store-mode: None`).

use std::borrow::Cow;
use std::sync::Arc;

use dashmap::mapref::entry::Entry;
use dashmap::DashMap;

use super::{HeartbeatStore, ProxyStore};
use crate::model::proxy::Proxy;

/// Keeps the running proxies in memory.
///
/// The proxies are shared, so the lookups of the data plane never copy them. They are indexed by their target
/// and by their user, so a request costs the same with one running app as with thousands.
#[derive(Debug, Default)]
pub struct MemoryProxyStore {
    proxies: DashMap<String, Arc<Proxy>>,
    /// Target id to the proxies that use it (several for a shared container).
    by_target: Index,
    /// User (see [`MemoryProxyStore::user_key`]) to the proxies they own.
    by_user: Index,
    /// Whether user names are compared case sensitively (`proxy.username-case-sensitive`).
    case_sensitive_users: bool,
}

/// The proxies by one of their properties.
#[derive(Debug, Default)]
struct Index(DashMap<String, Vec<Arc<Proxy>>>);

impl Index {
    /// Adds a proxy, or replaces it in one step: a lookup finds the old one or the new one, never nothing
    /// (which would tell the browser that the app was stopped).
    fn put(&self, key: &str, proxy: &Arc<Proxy>) {
        let mut entry = self.0.entry(key.to_string()).or_default();
        match entry.iter_mut().find(|existing| existing.id == proxy.id) {
            Some(existing) => *existing = proxy.clone(),
            None => entry.push(proxy.clone()),
        }
    }

    fn remove(&self, key: &str, proxy_id: &str) {
        if let Some(mut entry) = self.0.get_mut(key) {
            entry.retain(|proxy| proxy.id != proxy_id);
        }
        self.0.remove_if(key, |_, proxies| proxies.is_empty());
    }
}

impl MemoryProxyStore {
    /// Creates a store.
    pub fn new(case_sensitive_users: bool) -> Self {
        MemoryProxyStore {
            case_sensitive_users,
            ..MemoryProxyStore::default()
        }
    }

    /// The user in the form that is compared.
    fn user_key<'a>(&self, user_id: &'a str) -> Cow<'a, str> {
        if self.case_sensitive_users {
            Cow::Borrowed(user_id)
        } else {
            Cow::Owned(user_id.to_ascii_lowercase())
        }
    }

    /// The key of a proxy in `by_user`.
    fn owner_key<'a>(&self, proxy: &'a Proxy) -> Option<Cow<'a, str>> {
        proxy
            .user_id
            .as_deref()
            .map(|user_id| self.user_key(user_id))
    }

    fn index(&self, proxy: &Arc<Proxy>) {
        self.by_target.put(proxy.target_id(), proxy);
        if let Some(owner) = self.owner_key(proxy) {
            self.by_user.put(&owner, proxy);
        }
    }

    /// Removes a proxy from the indexes, except from the entries its replacement uses as well.
    fn remove_from_indexes(&self, proxy: &Proxy, replacement: Option<&Proxy>) {
        if replacement.map(Proxy::target_id) != Some(proxy.target_id()) {
            self.by_target.remove(proxy.target_id(), &proxy.id);
        }
        if let Some(owner) = self.owner_key(proxy) {
            if replacement
                .and_then(|replacement| self.owner_key(replacement))
                .as_ref()
                != Some(&owner)
            {
                self.by_user.remove(&owner, &proxy.id);
            }
        }
    }

    /// Adds or replaces a proxy. The entry of the proxy stays locked until the indexes are changed, so two
    /// changes of one proxy cannot leave them with a mix of both; the lookups never hold a lock of an index
    /// while they take the one of a proxy.
    fn put(&self, proxy: &Proxy) {
        let proxy = Arc::new(proxy.clone());
        match self.proxies.entry(proxy.id.clone()) {
            Entry::Occupied(mut entry) => {
                let previous = entry.insert(proxy.clone());
                self.index(&proxy);
                self.remove_from_indexes(&previous, Some(&proxy));
            }
            Entry::Vacant(entry) => {
                let _locked = entry.insert(proxy.clone());
                self.index(&proxy);
            }
        }
    }
}

#[async_trait::async_trait]
impl ProxyStore for MemoryProxyStore {
    fn all_proxies(&self) -> Vec<Proxy> {
        self.proxies
            .iter()
            .map(|entry| (**entry.value()).clone())
            .collect()
    }

    fn add_proxy(&self, proxy: &Proxy) {
        self.put(proxy);
    }

    fn update_proxy(&self, proxy: &Proxy) {
        self.put(proxy);
    }

    fn remove_proxy(&self, proxy: &Proxy) {
        if let Entry::Occupied(entry) = self.proxies.entry(proxy.id.clone()) {
            self.remove_from_indexes(entry.get(), None);
            entry.remove();
        }
    }

    fn proxy(&self, proxy_id: &str) -> Option<Proxy> {
        self.proxies
            .get(proxy_id)
            .map(|entry| (**entry.value()).clone())
    }

    async fn shared_proxy(&self, proxy_id: &str) -> Option<Arc<Proxy>> {
        self.proxies
            .get(proxy_id)
            .map(|entry| entry.value().clone())
    }

    async fn shared_user_proxies(&self, user_id: &str) -> Vec<Arc<Proxy>> {
        self.by_user
            .0
            .get(self.user_key(user_id).as_ref())
            .map(|proxies| proxies.clone())
            .unwrap_or_default()
    }

    async fn user_proxy_by_target(&self, user_id: &str, target_id: &str) -> Option<Arc<Proxy>> {
        let user = self.user_key(user_id);
        self.by_target
            .0
            .get(target_id)?
            .iter()
            .find(|proxy| self.owner_key(proxy).as_ref() == Some(&user))
            .cloned()
    }

    fn user_proxies(&self, user_id: &str) -> Vec<Proxy> {
        self.by_user
            .0
            .get(self.user_key(user_id).as_ref())
            .map(|proxies| proxies.iter().map(|proxy| (**proxy).clone()).collect())
            .unwrap_or_default()
    }

    fn count(&self) -> usize {
        self.proxies.len()
    }
}

/// Keeps the last heartbeat of every proxy in memory.
#[derive(Debug, Default)]
pub struct MemoryHeartbeatStore {
    heartbeats: DashMap<String, i64>,
}

impl MemoryHeartbeatStore {
    /// Creates a store.
    pub fn new() -> Self {
        MemoryHeartbeatStore::default()
    }
}

impl HeartbeatStore for MemoryHeartbeatStore {
    fn update(&self, proxy_id: &str, timestamp: i64) {
        self.heartbeats.insert(proxy_id.to_string(), timestamp);
    }

    fn get(&self, proxy_id: &str) -> Option<i64> {
        self.heartbeats.get(proxy_id).map(|entry| *entry.value())
    }

    fn remove(&self, proxy_id: &str) {
        self.heartbeats.remove(proxy_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::proxy::ProxyStatus;

    fn proxy(id: &str, user: &str, spec: &str) -> Proxy {
        let mut proxy = Proxy::new(id, ProxyStatus::Up);
        proxy.user_id = Some(user.to_string());
        proxy.spec_id = Some(spec.to_string());
        proxy
    }

    #[test]
    fn stores_and_finds_proxies() {
        let store = MemoryProxyStore::new(true);
        store.add_proxy(&proxy("a", "jack", "01_hello"));
        store.add_proxy(&proxy("b", "jack", "02_other"));
        store.add_proxy(&proxy("c", "jeff", "01_hello"));

        assert_eq!(store.count(), 3);
        assert_eq!(store.count_by_spec("01_hello"), 2);
        assert_eq!(
            store.proxy("a").map(|proxy| proxy.id),
            Some("a".to_string())
        );
        assert!(store.proxy("nope").is_none());

        let mut jack: Vec<String> = store
            .user_proxies("jack")
            .into_iter()
            .map(|proxy| proxy.id)
            .collect();
        jack.sort();
        assert_eq!(jack, ["a", "b"]);
        assert_eq!(store.user_proxies("jeff").len(), 1);
        assert!(store.user_proxies("unknown").is_empty());
    }

    #[test]
    fn updates_and_removes_proxies() {
        let store = MemoryProxyStore::new(true);
        let proxy = proxy("a", "jack", "01_hello");
        store.add_proxy(&proxy);

        let stopping = proxy.with_status(ProxyStatus::Stopping);
        store.update_proxy(&stopping);
        assert_eq!(
            store.proxy("a").map(|proxy| proxy.status),
            Some(ProxyStatus::Stopping)
        );

        store.remove_proxy(&stopping);
        assert!(store.proxy("a").is_none());
        assert_eq!(store.count(), 0);
    }

    #[test]
    fn honours_case_insensitive_user_names() {
        let store = MemoryProxyStore::new(false);
        store.add_proxy(&proxy("a", "Jack", "01_hello"));
        assert_eq!(store.user_proxies("jack").len(), 1);

        let store = MemoryProxyStore::new(true);
        store.add_proxy(&proxy("a", "Jack", "01_hello"));
        assert!(store.user_proxies("jack").is_empty());
    }

    #[tokio::test]
    async fn finds_the_proxy_of_a_user_by_its_target() {
        let store = MemoryProxyStore::new(false);
        let find = |user: &'static str, target: &'static str| {
            let store = &store;
            async move {
                let found = store.user_proxy_by_target(user, target).await;
                found.map(|proxy| proxy.id.clone())
            }
        };

        // two users on one shared container, and an app with a container of its own
        for (id, user) in [("a", "Jack"), ("b", "jeff")] {
            let mut proxy = proxy(id, user, "shared");
            proxy.target_id = Some("container".to_string());
            store.add_proxy(&proxy);
        }
        store.add_proxy(&proxy("c", "jack", "own"));
        assert_eq!(find("jack", "container").await.as_deref(), Some("a"));
        assert_eq!(find("jeff", "container").await.as_deref(), Some("b"));
        assert_eq!(find("jack", "c").await.as_deref(), Some("c"));
        assert_eq!(find("jeff", "c").await, None, "only the owner finds an app");
        assert_eq!(find("jack", "a").await, None, "the app uses another target");

        // the indexes follow the changes of a proxy
        let mut moved = proxy("c", "jeff", "own");
        moved.target_id = Some("other".to_string());
        store.update_proxy(&moved);
        assert_eq!(find("jack", "c").await, None);
        assert_eq!(find("jeff", "other").await.as_deref(), Some("c"));
        assert_eq!(store.user_proxies("jack").len(), 1);
        assert_eq!(store.user_proxies("jeff").len(), 2);

        store.remove_proxy(&proxy("a", "jack", "shared"));
        assert_eq!(find("jack", "container").await, None);
        assert_eq!(find("jeff", "container").await.as_deref(), Some("b"));
        store.remove_proxy(&proxy("b", "jeff", "shared"));
        store.remove_proxy(&proxy("c", "jeff", "own"));
        assert!(store.by_target.0.is_empty(), "nothing is left behind");
        assert!(store.by_user.0.is_empty(), "nothing is left behind");
    }

    #[test]
    fn stores_heartbeats() {
        let store = MemoryHeartbeatStore::new();
        assert!(store.get("a").is_none());
        store.update("a", 1000);
        assert_eq!(store.get("a"), Some(1000));
        store.update("a", 2000);
        assert_eq!(store.get("a"), Some(2000));
        store.remove("a");
        assert!(store.get("a").is_none());
    }
}
