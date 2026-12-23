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

//! What somebody on the internet can try against a public server: each test is the attack, and fails when it
//! works. See `docs/SECURITY_REVIEW.md` for the findings and `docs/HARDENING.md` for the settings.

mod common;

use std::time::{Duration, Instant};

use common::{TestClient, TestInstance};
use containerproxy::model::proxy::ProxyStatus;
use futures::StreamExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn config(settings: &str) -> String {
    format!(
        r##"
proxy:
  title: Abuse Test
  authentication: simple
  container-backend: local
  container-wait-timeout: 15000
  heartbeat-rate: 5000
  heartbeat-timeout: -1
{settings}
  users:
    - name: jack
      password: password
    - name: jeff
      password: password
  specs:
    - id: 01_hello
      container-image: sp-testapp
      container-cmd: [ "sp-testapp" ]
    - id: silent
      container-image: sp-testapp
      container-cmd: [ "sleep", "60" ]
      stop-on-logout: false
"##
    )
}

async fn start_app(instance: &TestInstance, client: &TestClient) -> String {
    let started: serde_json::Value = client
        .post(instance.url("/app_i/01_hello/_"))
        .send()
        .await
        .expect("start request")
        .json()
        .await
        .expect("json");
    let proxy_id = started["data"]["id"].as_str().expect("id").to_string();
    let status: serde_json::Value = client
        .get(instance.url(&format!(
            "/api/proxy/{proxy_id}/status?watch=true&timeout=15"
        )))
        .send()
        .await
        .expect("status request")
        .json()
        .await
        .expect("json");
    assert_eq!(status["data"]["status"], "Up", "{status}");
    proxy_id
}

/// Tries to log in, and returns where the form sends the browser.
async fn try_login(instance: &TestInstance, user: &str, password: &str) -> String {
    let client = instance.client();
    let token = instance.csrf_token(&client).await;
    let response = client
        .post(instance.url("/login"))
        .header("Accept", "text/html")
        .form(&[
            ("username", user),
            ("password", password),
            ("_csrf", &token),
        ])
        .send()
        .await
        .expect("login request");
    response
        .headers()
        .get("location")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string()
}

#[tokio::test]
async fn passwords_cannot_be_guessed() {
    let instance = TestInstance::start(&config("  max-failed-logins: 3")).await;
    for _ in 0..3 {
        assert_eq!(
            try_login(&instance, "jack", "wrong").await,
            "/login?error=true"
        );
    }
    // even the right password is not checked anymore, otherwise guessing would still work
    assert_eq!(
        try_login(&instance, "jack", "password").await,
        "/login?error=throttled"
    );
    // HTTP Basic is the same door
    let response = instance
        .client()
        .get(instance.url("/api/proxy"))
        .basic_auth("jack", Some("password"))
        .send()
        .await
        .expect("api request");
    assert_eq!(response.status(), 429);
    let wait: u64 = response.headers()["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=300).contains(&wait), "{wait}");

    // other users are not affected, and logging in often is not a failure
    for _ in 0..5 {
        assert!(try_login(&instance, "jeff", "password")
            .await
            .starts_with("/auth-success"));
    }
    instance.stop();
}

#[tokio::test]
async fn a_forged_client_address_does_not_give_more_guesses() {
    let instance = TestInstance::start(&config("  max-failed-logins: 3")).await;
    let mut refused = 0;
    for attempt in 0..6 {
        let response = instance
            .client()
            .get(instance.url("/api/proxy"))
            .header("X-Forwarded-For", format!("203.0.113.{attempt}"))
            .basic_auth("jack", Some("wrong"))
            .send()
            .await
            .expect("api request");
        refused += usize::from(response.status() == 429);
    }
    assert_eq!(refused, 3);
    instance.stop();
}

#[tokio::test]
async fn a_client_that_ignores_cookies_does_not_fill_the_memory() {
    let instance = TestInstance::start(&config("  max-sessions: 100")).await;
    let jack = instance.login("jack", "password").await;
    let flood = futures::stream::iter(0..2000)
        .map(|_| async {
            let response = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap()
                .get(instance.url("/app/x"))
                .header("Accept", "text/html")
                .send()
                .await
                .expect("request");
            assert_eq!(response.status(), 302);
        })
        .buffer_unordered(16)
        .collect::<Vec<_>>();
    flood.await;
    // the visitor who was there before is still logged in
    let response = jack
        .get(instance.url("/api/proxy"))
        .send()
        .await
        .expect("api request");
    assert_eq!(response.status(), 200);
    instance.stop();
}

#[tokio::test]
async fn starts_are_limited_and_their_answer_says_when_to_try_again() {
    let instance = TestInstance::start(&config(
        "  max-app-starts-per-minute: 2\n  default-max-instances: -1",
    ))
    .await;
    let jack = instance.login("jack", "password").await;
    let mut answers = Vec::new();
    for name in ["a", "b", "c"] {
        let response = jack
            .post(instance.url(&format!("/app_i/01_hello/{name}")))
            .send()
            .await
            .expect("start request");
        answers.push(response.status().as_u16());
        if response.status() == 429 {
            assert!(response.headers().contains_key("retry-after"));
        }
    }
    assert_eq!(answers, [200, 200, 429]);
    instance.stop();
}

#[tokio::test]
async fn parallel_starts_cannot_exceed_the_capacity_of_the_server() {
    let instance = TestInstance::start(&config(
        "  max-total-instances: 2\n  default-max-instances: -1",
    ))
    .await;
    let clients = [
        instance.login("jack", "password").await,
        instance.login("jeff", "password").await,
    ];
    let starts = (0..24).map(|index| {
        clients[index % 2]
            .post(instance.url(&format!("/app_i/01_hello/i{index}")))
            .send()
    });
    let started = futures::future::join_all(starts)
        .await
        .into_iter()
        .filter(|response| response.as_ref().is_ok_and(|answer| answer.status() == 200))
        .count();
    assert_eq!(started, 2);
    instance.stop();
}

#[tokio::test]
async fn starting_and_stopping_in_a_loop_does_not_run_more_containers_than_allowed() {
    let instance = TestInstance::start(&config("  default-max-instances: 1")).await;
    let jack = instance.login("jack", "password").await;
    // an app that never answers, so its start takes until the time-out
    let start = || jack.post(instance.url("/app_i/silent/_")).send();
    let first: serde_json::Value = start().await.unwrap().json().await.unwrap();
    let proxy_id = first["data"]["id"].as_str().expect("id");
    tokio::time::sleep(Duration::from_millis(500)).await;
    jack.put(instance.url(&format!("/api/proxy/{proxy_id}/status")))
        .json(&serde_json::json!({"status": "Stopping"}))
        .send()
        .await
        .expect("stop request");

    // as long as the first container may exist it counts
    let began = Instant::now();
    loop {
        let known = instance.state.proxies.proxy(proxy_id);
        if start().await.unwrap().status() == 200 {
            assert!(
                instance.state.proxies.proxy(proxy_id).is_none(),
                "a second app started while the first one was still {:?}",
                known.map(|proxy| proxy.status)
            );
            break;
        }
        assert!(
            began.elapsed() < Duration::from_secs(5),
            "a stopped start must end soon, not after its time-out"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    instance.stop();
}

#[tokio::test]
async fn an_app_that_is_not_up_never_gets_a_request() {
    // the target of a paused app belongs to whoever got its port in the meantime
    let instance = TestInstance::start(&config("")).await;
    let jack = instance.login("jack", "password").await;
    let proxy_id = start_app(&instance, &jack).await;
    let page = instance.url(&format!("/app_proxy/{proxy_id}/"));
    assert_eq!(jack.get(&page).send().await.unwrap().status(), 200);

    let proxy = instance.state.proxies.proxy(&proxy_id).expect("the proxy");
    for status in [
        ProxyStatus::Pausing,
        ProxyStatus::Paused,
        ProxyStatus::Resuming,
        ProxyStatus::Stopping,
        ProxyStatus::New,
    ] {
        instance
            .state
            .store
            .update_proxy(&proxy.with_status(status));
        for path in ["app_proxy", "api/route"] {
            let url = instance.url(&format!("/{path}/{proxy_id}/"));
            let answer = jack.get(&url).send().await.unwrap();
            assert!(
                [403, 410].contains(&answer.status().as_u16()),
                "{path} while {status}: {}",
                answer.status()
            );
        }
    }
    instance.state.store.update_proxy(&proxy);
    instance.stop();
}

#[tokio::test]
async fn open_websockets_end_when_the_access_ends() {
    let instance = TestInstance::start(&config("  default-stop-proxy-on-logout: false")).await;
    let closes = |mut socket: tokio_tungstenite::WebSocketStream<_>| async move {
        // the app says hello first; after that nothing but the end may come
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(Ok(_)) = socket.next().await {}
        })
        .await
        .is_ok()
    };

    // the user logs out, and their app keeps running
    let jack = instance.login("jack", "password").await;
    let proxy_id = start_app(&instance, &jack).await;
    let socket = open_websocket(&instance, &jack, &proxy_id).await;
    jack.get(instance.url("/logout")).send().await.unwrap();
    assert!(closes(socket).await, "a logout must end the websocket");
    assert!(instance.state.proxies.proxy(&proxy_id).is_some());

    // the app is stopped
    let jack = instance.login("jack", "password").await;
    let socket = open_websocket(&instance, &jack, &proxy_id).await;
    jack.put(instance.url(&format!("/api/proxy/{proxy_id}/status")))
        .json(&serde_json::json!({"status": "Stopping"}))
        .send()
        .await
        .unwrap();
    assert!(closes(socket).await, "a stopped app must end the websocket");
    instance.stop();
}

async fn open_websocket(
    instance: &TestInstance,
    client: &TestClient,
    proxy_id: &str,
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
    let host = instance.base_url.trim_start_matches("http://").to_string();
    let request = tokio_tungstenite::tungstenite::http::Request::builder()
        .uri(format!("ws://{host}/app_proxy/{proxy_id}/ws"))
        .header("Host", &host)
        .header("Cookie", instance.session_cookie(client).expect("cookie"))
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header(
            "Sec-WebSocket-Key",
            tokio_tungstenite::tungstenite::handshake::client::generate_key(),
        )
        .body(())
        .expect("request");
    let (socket, _) = tokio_tungstenite::connect_async(request)
        .await
        .expect("websocket");
    // the tunnel is registered right after the handshake
    tokio::time::sleep(Duration::from_millis(200)).await;
    socket
}

#[tokio::test]
#[ignore = "waits for the 30 second time-outs; run with --ignored"]
async fn slow_and_silent_connections_are_closed() {
    let instance = TestInstance::start(&config("")).await;
    let host = instance.base_url.trim_start_matches("http://").to_string();
    let attacks: [(&str, &[u8]); 4] = [
        ("nothing", b""),
        ("half of the HTTP/2 preface", b"PRI * HTTP"),
        ("half of the headers", b"GET / HTTP/1.1\r\nHost: x\r\n"),
        (
            "a body that never comes",
            b"POST /login HTTP/1.1\r\nHost: x\r\n\
              Content-Type: application/x-www-form-urlencoded\r\nContent-Length: 1000\r\n\r\na",
        ),
    ];
    let results = futures::future::join_all(attacks.map(|(name, bytes)| {
        let host = host.clone();
        async move {
            let mut socket = tokio::net::TcpStream::connect(host).await.unwrap();
            socket.write_all(bytes).await.unwrap();
            let mut answer = Vec::new();
            let closed =
                tokio::time::timeout(Duration::from_secs(45), socket.read_to_end(&mut answer))
                    .await
                    .is_ok();
            (name, closed)
        }
    }))
    .await;
    for (name, closed) in results {
        assert!(closed, "a client that sends {name} keeps its connection");
    }
    instance.stop();
}
