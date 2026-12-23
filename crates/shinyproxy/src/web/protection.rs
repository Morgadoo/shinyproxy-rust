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

//! Protection of a server that anybody on the internet can reach.
//!
//! * [`LoginGuard`] refuses more login attempts after too many failed ones, so passwords cannot be guessed and
//!   a password hash (which is expensive on purpose) cannot be computed over and over;
//! * [`Throttle`] limits how many apps one client or user starts per minute;
//! * [`ClientAddress`] tells which client a request comes from, also behind a reverse proxy;
//! * [`read_own_bodies`] limits how long and how large the requests to ShinyProxy itself may be.
//!
//! The Java implementation leaves all of this to the reverse proxy in front of it.

use std::hash::Hash;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::Request;
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use dashmap::DashMap;

/// The address of the other side of the connection, added to every request by the server.
#[derive(Debug, Clone, Copy)]
pub struct PeerAddress(pub SocketAddr);

/// The client a request comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClientAddress {
    /// The address of the client itself.
    Client(IpAddr),
    /// The address of a machine that may speak for many clients: a private address without
    /// `server.forward-headers-strategy` is probably the reverse proxy.
    Shared(IpAddr),
}

impl ClientAddress {
    /// The client of a request.
    ///
    /// `X-Forwarded-For` is only used when the configuration says that a reverse proxy sets it
    /// (`server.forward-headers-strategy`), because anybody can send the header. A client can also put
    /// addresses in front of the ones the proxies append, so the list is read from the end: the first address
    /// that is not one of a private network is the client.
    pub fn of(request: &Request, trust_forwarded: bool) -> ClientAddress {
        let peer = request
            .extensions()
            .get::<PeerAddress>()
            .map_or(IpAddr::V6(Ipv6Addr::UNSPECIFIED), |peer| peer.0.ip())
            .to_canonical();
        if trust_forwarded {
            let forwarded = forwarded_for(request.headers());
            let client = forwarded.iter().rev().find(|address| !is_private(address));
            if let Some(client) = client.or(forwarded.first()) {
                return ClientAddress::Client(network(*client));
            }
            return ClientAddress::Client(network(peer));
        }
        if is_private(&peer) {
            ClientAddress::Shared(peer)
        } else {
            ClientAddress::Client(network(peer))
        }
    }
}

/// The addresses of the `X-Forwarded-For` headers, in their order.
fn forwarded_for(headers: &HeaderMap) -> Vec<IpAddr> {
    headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|entry| {
            let entry = entry.trim();
            entry
                .parse::<IpAddr>()
                .or_else(|_| entry.parse::<SocketAddr>().map(|address| address.ip()))
                .ok()
                .map(|address| address.to_canonical())
        })
        .collect()
}

/// Whether an address belongs to a private network (or to this machine).
fn is_private(address: &IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => {
            let [first, second, ..] = address.octets();
            address.is_private()
                || address.is_loopback()
                || address.is_link_local()
                || address.is_unspecified()
                // carrier-grade NAT, also used inside Kubernetes clusters
                || (first == 100 && (64..128).contains(&second))
        }
        IpAddr::V6(address) => {
            address.is_loopback()
                || address.is_unspecified()
                || address.is_unique_local()
                || address.is_unicast_link_local()
        }
    }
}

/// An IPv6 client has a whole /64 of addresses, so the network counts.
fn network(address: IpAddr) -> IpAddr {
    match address {
        IpAddr::V4(_) => address,
        IpAddr::V6(address) => {
            let [a, b, c, d, ..] = address.segments();
            IpAddr::V6(Ipv6Addr::new(a, b, c, d, 0, 0, 0, 0))
        }
    }
}

/// Counts events per key in a fixed window.
#[derive(Debug)]
pub struct Throttle<K: Eq + Hash> {
    limit: u32,
    window: Duration,
    counts: DashMap<K, (Instant, u32)>,
}

impl<K: Eq + Hash> Throttle<K> {
    /// The most keys that are remembered; the oldest windows are over by then or are dropped.
    const MAX_KEYS: usize = 100_000;

    /// Allows `limit` events per window; a negative limit allows everything.
    pub fn new(limit: i64, window: Duration) -> Self {
        Throttle {
            limit: if limit < 0 {
                u32::MAX
            } else {
                u32::try_from(limit).unwrap_or(u32::MAX)
            },
            window,
            counts: DashMap::new(),
        }
    }

    /// Counts an event; the error is how long to wait when there were too many.
    pub fn count(&self, key: K) -> Result<(), Duration> {
        if self.limit == u32::MAX {
            return Ok(());
        }
        if self.counts.len() >= Self::MAX_KEYS {
            self.counts
                .retain(|_, (start, _)| start.elapsed() < self.window);
            if self.counts.len() >= Self::MAX_KEYS {
                self.counts.clear();
            }
        }
        let mut entry = self.counts.entry(key).or_insert((Instant::now(), 0));
        let (start, count) = entry.value_mut();
        let age = start.elapsed();
        if age >= self.window {
            (*start, *count) = (Instant::now(), 0);
        } else if *count >= self.limit {
            return Err(self.window - age);
        }
        *count += 1;
        Ok(())
    }

    /// Takes back an event that turned out not to count.
    fn uncount(&self, key: &K) {
        if let Some(mut entry) = self.counts.get_mut(key) {
            let count = &mut entry.value_mut().1;
            *count = count.saturating_sub(1);
        }
    }

    /// Forgets the events of a key.
    fn clear(&self, key: &K) {
        self.counts.remove(key);
    }
}

/// How long the failed logins count.
const LOGIN_WINDOW: Duration = Duration::from_secs(5 * 60);

/// Limits the failed logins.
#[derive(Debug)]
pub struct LoginGuard {
    /// Per client and user name, so an attacker does not lock out a user who comes from somewhere else.
    by_user: Throttle<(ClientAddress, String)>,
    /// Per client, against trying one password for many users. Ten times as many, because several people may
    /// share an address.
    by_client: Throttle<IpAddr>,
}

/// A login attempt that is being checked. It counts as failed from the start, so parallel attempts cannot get
/// past the limit; [`LoginAttempt::succeeded`] takes it back.
#[derive(Debug)]
pub struct LoginAttempt<'a> {
    guard: &'a LoginGuard,
    client: ClientAddress,
    user: String,
}

impl LoginGuard {
    /// Allows `max_failed` failed logins per client and user in five minutes (negative: no limit).
    pub fn new(max_failed: i64) -> Self {
        LoginGuard {
            by_user: Throttle::new(max_failed, LOGIN_WINDOW),
            by_client: Throttle::new(max_failed.saturating_mul(10), LOGIN_WINDOW),
        }
    }

    /// Starts an attempt; the error is how long to wait.
    pub fn attempt(&self, client: ClientAddress, user: &str) -> Result<LoginAttempt<'_>, Duration> {
        // the name is only a key here: long ones are cut, so they cannot fill the memory
        let user: String = user.trim().to_lowercase().chars().take(128).collect();
        self.by_user.count((client, user.clone()))?;
        // the address of a reverse proxy says nothing about one client
        if let ClientAddress::Client(address) = client {
            if let Err(wait) = self.by_client.count(address) {
                self.by_user.uncount(&(client, user));
                return Err(wait);
            }
        }
        Ok(LoginAttempt {
            guard: self,
            client,
            user,
        })
    }
}

impl LoginAttempt<'_> {
    /// The password was right: the failed attempts before it are forgotten.
    pub fn succeeded(self) {
        // (only those for this user, otherwise an attacker could reset the count with an own account)
        self.guard.by_user.clear(&(self.client, self.user));
        if let ClientAddress::Client(address) = self.client {
            self.guard.by_client.uncount(&address);
        }
    }
}

/// The answer to a client that does something too often, for browsers and scripts alike.
pub fn too_many_requests(wait: Duration) -> Response {
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(header::RETRY_AFTER, (wait.as_secs() + 1).to_string())],
        axum::Json(serde_json::json!({"status": "fail", "data": "too many requests"})),
    )
        .into_response()
}

/// The largest body of a request to ShinyProxy itself (the default of axum).
const MAX_BODY: usize = 2 * 1024 * 1024;
/// How long a client may take to send it.
const BODY_TIMEOUT: Duration = Duration::from_secs(30);

/// Reads the body of a request before it is handled, so that a client that sends it byte by byte does not
/// keep a connection forever. The requests to the apps are streamed and have no limit.
pub async fn read_own_bodies(
    axum::extract::State(context): axum::extract::State<String>,
    request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path();
    let path = path.strip_prefix(context.as_str()).unwrap_or(path);
    let for_an_app = ["/app_proxy/", "/app_direct", "/api/route/", "/grafana"]
        .iter()
        .any(|prefix| path.starts_with(prefix));
    if for_an_app || matches!(*request.method(), Method::GET | Method::HEAD) {
        return next.run(request).await;
    }

    let (parts, body) = request.into_parts();
    let status =
        match tokio::time::timeout(BODY_TIMEOUT, axum::body::to_bytes(body, MAX_BODY)).await {
            Ok(Ok(body)) => return next.run(Request::from_parts(parts, Body::from(body))).await,
            Ok(Err(_)) => StatusCode::PAYLOAD_TOO_LARGE,
            Err(_) => StatusCode::REQUEST_TIMEOUT,
        };
    // the rest of the body is not read, so the connection cannot be used again
    (status, [(header::CONNECTION, "close")]).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(peer: &str, forwarded: &[&str]) -> Request {
        let mut request = Request::new(Body::empty());
        let peer = SocketAddr::new(peer.parse().unwrap(), 1234);
        request.extensions_mut().insert(PeerAddress(peer));
        for value in forwarded {
            request
                .headers_mut()
                .append("x-forwarded-for", value.parse().unwrap());
        }
        request
    }

    #[test]
    fn a_client_cannot_choose_its_own_address() {
        let client = |peer: &str, forwarded: &[&str], trust| {
            ClientAddress::of(&request(peer, forwarded), trust)
        };
        let address = |text: &str| ClientAddress::Client(text.parse().unwrap());

        // without the setting the header is ignored
        assert_eq!(
            client("203.0.113.9", &["1.2.3.4"], false),
            address("203.0.113.9")
        );
        assert_eq!(
            client("10.0.0.1", &["1.2.3.4"], false),
            ClientAddress::Shared("10.0.0.1".parse().unwrap())
        );
        // with it, what the client sent itself comes before what the proxies appended
        assert_eq!(
            client("10.0.0.1", &["1.2.3.4, 203.0.113.9, 10.0.0.2"], true),
            address("203.0.113.9")
        );
        assert_eq!(
            client("10.0.0.1", &["1.2.3.4", "203.0.113.9:4711"], true),
            address("203.0.113.9")
        );
        assert_eq!(
            client("10.0.0.1", &["192.168.1.7"], true),
            address("192.168.1.7")
        );
        assert_eq!(client("10.0.0.1", &["nonsense"], true), address("10.0.0.1"));
        // the addresses of one IPv6 network are one client, and mapped IPv4 addresses are IPv4
        assert_eq!(
            client("2001:db8:1:2:3:4:5:6", &[], false),
            client("2001:db8:1:2:ffff::1", &[], false)
        );
        assert_eq!(
            client("::ffff:203.0.113.9", &[], false),
            address("203.0.113.9")
        );
    }

    #[test]
    fn failed_logins_are_limited_per_client_and_user() {
        let guard = LoginGuard::new(3);
        let attacker = ClientAddress::Client("203.0.113.9".parse().unwrap());
        let visitor = ClientAddress::Client("198.51.100.1".parse().unwrap());

        // attempts that are still being checked count as well
        let running: Vec<_> = (0..3).map(|_| guard.attempt(attacker, "jack")).collect();
        assert!(running.iter().all(Result::is_ok));
        assert!(guard.attempt(attacker, " JACK").is_err());
        assert!(
            guard.attempt(visitor, "jack").is_ok(),
            "jack himself can log in"
        );

        // a right password clears the count, a wrong one does not
        guard.attempt(visitor, "jack").unwrap();
        guard.attempt(visitor, "jack").unwrap().succeeded();
        for _ in 0..3 {
            guard.attempt(visitor, "jack").unwrap();
        }
        assert!(guard.attempt(visitor, "jack").is_err());
    }

    #[test]
    fn one_client_cannot_try_many_users() {
        let guard = LoginGuard::new(3);
        let allowed = |client| {
            (0..1000)
                .filter(|user| guard.attempt(client, &format!("user{user}")).is_ok())
                .count()
        };
        assert_eq!(
            allowed(ClientAddress::Client("203.0.113.9".parse().unwrap())),
            30
        );
        // behind an unknown reverse proxy everybody has the same address
        assert_eq!(
            allowed(ClientAddress::Shared("10.0.0.1".parse().unwrap())),
            1000
        );
        assert!(LoginGuard::new(-1)
            .attempt(ClientAddress::Shared("10.0.0.1".parse().unwrap()), "x")
            .is_ok());
    }

    #[test]
    fn a_throttle_starts_again_after_its_window() {
        let throttle = Throttle::new(2, Duration::from_millis(50));
        assert!(throttle.count("a").is_ok());
        assert!(throttle.count("a").is_ok());
        assert!(throttle.count("a").unwrap_err() <= Duration::from_millis(50));
        assert!(throttle.count("b").is_ok());
        std::thread::sleep(Duration::from_millis(60));
        assert!(throttle.count("a").is_ok());
    }
}
