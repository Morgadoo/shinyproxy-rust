# Security review and feature parity

There were two reviews: the second one (December 2026) looked at a server that anybody on the internet can reach, the
first one (October 2026) at everything else. How to run such a server is in [HARDENING.md](HARDENING.md).

# Second review: a public server (December 2026)

Two independent reviews of the code, and live attacks on a running server. Each finding was confirmed in the code
before it was fixed; the ones marked with ⚔ were also carried out against the old version.

| # | Severity | Finding | Fix |
| --- | --- | --- | --- |
| 1 | **Critical** ⚔ | **Pausing an app could give its owner the app of another user.** (Docker backends.) A paused app kept its target while its host port went to the next app that started. When resuming failed because the port was taken, the app stayed in `Resuming`, which counted as available, so `/app_proxy/{own id}/` showed the app of the other user. | Only an app that is `Up` gets requests, a paused app keeps its ports, and an app that cannot be resumed is stopped. Tests: `an_app_that_is_not_up_never_gets_a_request`, `apps_can_be_paused_and_resumed`. |
| 2 | **High** ⚔ | **One client could use up the memory.** 160 000 requests without a cookie (4 seconds) added 558 MB of sessions; they were only removed after 30 minutes. | `proxy.max-sessions`; unused sessions go first. |
| 3 | **High** ⚔ | **Passwords could be guessed without a limit**: 6 000 attempts per second with plain text passwords. With bcrypt, 64 connections kept all cores busy, also through HTTP Basic on public files. | `proxy.max-failed-logins`, hashes on half of the cores at most, no HTTP Basic on public paths. |
| 4 | **High** | **Bearer tokens without an audience were accepted.** The library only compares an audience that exists, so a token the identity provider issued for any other application was a login. | The audience is required, also for id tokens. |
| 5 | **High** | **A burst of events ended its subscribers for good.** 1 024 failed logins at the wrong moment stopped the statistics, the metrics, the collection of logs, and the return of seats of pre-initialized apps, until a restart. | Subscribers go on after a gap, and seats have a queue of their own. |
| 6 | **High** ⚔ | **Connections could be held forever**: by sending nothing at all, half of the HTTP/2 preface, or a body that never comes. (The fix of finding 6 of the first review only covered headers.) | 30 seconds for each of them. |
| 7 | **High** with shared containers | **A `GET` with a body was sent again without the body**, but with its `Content-Length`. The app then reads the next request on that connection, which can be of another user, as the body. | Only requests without a body are repeated. |
| 8 | **Medium** | **Seats were lost** when a user stopped an app that was waiting for one, until no seat was left. | The seat is given back, and nobody waits for a stopped app. |
| 9 | **Medium** | **Starting and stopping in a loop went past `max-instances`**: a stopped app disappeared at once while its container was still being created. `max-total-instances` could be exceeded by parallel starts. | A stopped start counts until it ended, and the check and the creation are one step. |
| 10 | **Medium** | **WebSockets outlived the access to the app**: after a logout, after the app was stopped, and in a shared container into the time of the next user. A tunnel also stayed when the browser was gone and the app did not close its side. | They end with the app and the session, and five seconds after one side closed. |
| 11 | **Medium** | An app could install a service worker for the whole origin (`Service-Worker-Allowed: /`), including the login page, and it would stay after the app is gone. | Limited to the path of the app; `Clear-Site-Data` is removed. |
| 12 | **Medium** | Anybody with an account could send any number of mails with the issue form. | 10 in five minutes. |
| 13 | **Low** | User names in log messages could contain line breaks, and so forge log lines. | Control characters are replaced and long values are cut. |
| 14 | **Low** | Transferring the app of a user with a long name with accents ended the request in a panic. | Characters are cut, not bytes; ones that are not allowed in a URL are replaced. |
| 15 | **Low** | OpenID Connect: the user info could be about another subject than the id token, and requests to the provider had no time-out. | Compared, and 30 seconds. |
| 16 | **Low** | `Upgrade: h2c` was forwarded; an app that supports it would take requests ShinyProxy does not see. | Only `websocket` is. |
| 17 | **Low** | A Docker container that was created but did not start stayed behind, with its ports. The names of anonymous users had 48 random bits. The time zone could be 2 MB of any text. | Removed; 128 bits; checked. |
| 18 | Supply chain | `cargo build ... \|\| true` in the `Dockerfile` hid a failed build. The actions of the CI were referenced by tags, which their owners can move. | The build fails, and the actions are pinned to commits. |
| 19 | Supply chain | The lock file had 24 advisories in 11 crates, published since the first review: among them two XSS in `ammonia` (which cleans the descriptions of apps), eleven in the mail client, and an authorization bypass in `jsonwebtoken`. The Marvin attack in `rsa`, accepted until now, has a fix. | All updated (`sqlx` 0.9, `jsonwebtoken` 12, `kube` 5, ...); no vulnerability is accepted any more. |

Measured on the same machine, one attacking client:

| Attack | Before | After |
| --- | --- | --- |
| Memory after 160 000 requests without a cookie | 586 MB, still growing | 221 MB, at its limit |
| Passwords checked per second (64 connections, bcrypt) | 60, on all 4 cores | 10 in total, then 429 |
| Login page for others meanwhile (p50) | 12.2 ms | 1.4 ms |
| Silent and slow connections still open after 34 s | 150 of 200 | 0 of 200 |

**Open**, because they need a decision or a change in the deployment:

* Medium: apps on the same Docker network can reach each other without ShinyProxy. See *Around the apps* in
  [HARDENING.md](HARDENING.md).
* Medium: all apps share the origin of ShinyProxy (as in Java). The lasting fix is a domain per app.
* Low: no limit on the connections of one address, and no limit on the sessions in Redis; both belong into the
  reverse proxy.
* Low: the user name of OpenID Connect is the `email` claim by default (as in Java). With a provider where users
  choose their address without verifying it, use another `proxy.openid.username-attribute`.
* Not reviewed in depth: the Kubernetes and ECS backends.

# First review (October 2026)

This review covers the whole Rust implementation (about 42,000 lines) against ShinyProxy 3.2.4 /
ContainerProxy 1.2.4, the Java versions it replaces. It had three parts:

- a feature-parity inventory, made from the Java sources rather than from this repository's own docs;
- a security audit in five areas: authentication and sessions, authorization and web output, the reverse
  proxy, the container backends and expressions, and the supply chain;
- fixes for the confirmed problems, each with a regression test.

Severity uses the usual scale: **Critical** means remote and unauthenticated, or a complete break of user
isolation; **Low** means hardening.

Status after the fixes: `cargo test --workspace --all-targets` passes 590 tests, the Redis suites pass
(`SP_TEST_REDIS=1`), CI is green including the Docker, Kubernetes and LDAP jobs, `cargo clippy -D warnings`
is clean, and `cargo audit` reports nothing beyond one accepted, documented advisory.

## Fixed

| # | Severity | Finding | Fix |
| --- | --- | --- | --- |
| 1 | **Critical** | With `authentication: none`, every new visitor was the same user (`anonymous-69b097efd7b4`). The anonymous id was derived from the session id, which does not exist until a new session is first saved. Every visitor could therefore list, use and stop the apps of all the others. | A random UUID per session, as `NoAuthenticationBackend` does. Test: `every_anonymous_visitor_is_a_different_user`, which fails without the fix. |
| 2 | **High** | The `kubernetes-pod-patches`, `kubernetes-additional-(persistent-)manifests` and the `ecs-*` fields (EFS `root-directory`, bind volumes, roles, ...) were never evaluated. A per-user volume such as `path: /exports/#{proxy.userId}` reached the cluster verbatim, so all users shared one directory. An unquoted `subPath: #{...}` (a YAML comment) even mounted the whole volume. | Resolved in the same phases as Java: ECS in the first phase, Kubernetes in the final one. The YAML is parsed first and only its strings are evaluated, so a user value cannot inject YAML. Java evaluates the raw text, so that is still the fallback for the comment form. |
| 3 | **High** | LDAP accepted an empty password. A DN with an empty password is an *unauthenticated bind* (RFC 4513 §5.1.2), which Active Directory and others answer with success, so anyone could log in as anyone. | Empty user names and passwords are refused before binding, as Spring's `BindAuthenticator` does. |
| 4 | **High** (inherited from Java) | `webservice` authentication pasted the credentials into the JSON body unescaped. A password like `x","username":"attacker","password":"pw` made the service check the attacker's account while ShinyProxy logged in the victim. | The values are JSON-escaped. |
| 5 | **Medium** (inherited) | Kubernetes turned *any* environment value starting with `secretKeyRef:` into a secret reference, including `SHINYPROXY_USERNAME`. A user able to choose their name (OIDC `name`/`nickname`, self-registration) could read any Secret of the namespace from their app. | Only a reference written in `container-env` (or in the env file) becomes one. |
| 6 | **Medium** | No header-read timeout. `axum::serve` builds connections without a timer, which silently disables hyper's 30 s default. A single client could exhaust the file descriptors with idle or slowloris connections, without logging in. Applies to the main and the management port. | A serve loop that configures the timer: 30 s to send headers, 30 s keep-alive idle. |
| 7 | **Medium** | In-memory sessions were never removed. `tower_sessions::MemoryStore` only hides expired records, and every cookieless request creates one (with the requested URL). A script could grow the memory without bound (reproduced: +108 MB for 3,000 requests). | `MemorySessionStore` purges expired sessions; the saved post-login URL is limited to 2 KiB. |
| 8 | **Medium** | The Redis password was logged at INFO on every start (`Using the Redis store (redis://:secret@...)`) and repeated in connection errors. It was also not URL-encoded, so passwords with `@ / # ?` broke the URL. | The URL is redacted in logs and errors, and the credentials are percent-encoded. |
| 9 | **Medium** | Issue-report mail always went out without TLS, with the SMTP credentials. `spring.mail.properties` was parsed but ignored. | `mail.smtp.ssl.enable` / `starttls.required` / `starttls.enable` select TLS as with JavaMail. A warning is logged when credentials would be sent unencrypted. |
| 10 | **Medium** | bcrypt ran on the async runtime: 16 concurrent logins stalled every proxied app. Separately, the dummy hash for unknown users was malformed, so unknown users answered in 2 ms against 600 ms for known ones (user enumeration). | bcrypt runs on a blocking thread, and the dummy is a valid hash with the cost of the configured ones. |
| 11 | **Medium** | `spring.data.redis.sentinel.*` was marked *supported* but ignored. A Sentinel configuration connected to `localhost:6379` and sent the password there. | The server refuses to start with a Sentinel configuration, and the schema says *unsupported*. |
| 12 | **Low** | No equivalent of Spring's `StrictHttpFirewall`. `/app_i/01_hello/..%2F..%2Flogout` made the app page POST to `/logout`, and `..` segments escaped an app's `target-path`. | A request firewall with Spring's rules (encoded `/ \ . %`, `;`, `//`, dot segments, control characters), answering 400 like Java's `ErrorController`. The instance name is also validated on `GET /app_i/...`. |
| 13 | **Low** | `custom-header`: the session cookie alone kept a user logged in without the header (that is, without passing the reverse proxy), and a different header silently switched the session's user. | Same as `CustomHeaderAuthenticationFilter`: a request without the header is not authenticated, and a mismatching header is refused. |
| 14 | **Low** | OpenID Connect without `jwks-url` accepted an unverified id token. | Login fails closed, as Spring does (`missing_signature_verifier`). |
| 15 | **Low** | A request that loaded the session before `/logout` could save it again afterwards, logging the user back in. | `save` only updates existing sessions (`SET ... XX` in Redis). |
| 16 | **Low** | The client's `X-SP-UserId`/`X-SP-UserGroups` reached the app when the configured value was invalid, when `add-default-http-headers: false` was set, or when spelled `X_SP_UserId`. | Client copies of the identity headers and of the app's `http-headers` are always removed. |
| 17 | **Low** | SpEL: `Long.MIN_VALUE / -1` and integer overflow panicked; deeply nested expressions overflowed the stack and aborted the process. | Wrapping arithmetic, as in Java, and a nesting limit of 64 in the parser. |
| 18 | **Low** | `management.server.address` was ignored, so an actuator an admin had restricted to `127.0.0.1` in Java was exposed on all interfaces (the Prometheus metrics carry user ids). `/v3/api-docs` and `/swagger-ui` were public, while Java requires a login. | Both now behave as in Java. |
| 19 | **Medium** (Java same) | The ShinyProxy session cookie, and the `Authorization` header with a bearer token, were forwarded to the app containers. With re-used pre-initialized containers or apps that run user code, a previous user of a container could capture the next user's session. | The pair `name=value` of the current ShinyProxy session is removed from the forwarded `Cookie` header; a cookie of the app with the same name (`JSESSIONID` of a Java app) still reaches it. `Authorization` is dropped when ShinyProxy authenticated the request with it (bearer token or HTTP Basic). Applies to the WebSocket handshake and Grafana too. |
| 20 | **Low** (Java same) | `max-instances` was check-then-act, so parallel starts could exceed it (reproduced in 1 of 10 runs of 32 parallel starts). | The check and the creation of the proxy happen under a per-user lock (64 striped locks, so anonymous visitors cannot grow a lock table). Between the servers of a Redis realm the check stays best effort, as in Java. |
| 21 | **Low** | No connect timeout towards the apps: a black-holed app held a request for the operating system's timeout, three times with the retries. | 10 s connect timeout; responses stay unlimited (long polling, streaming). |
| 22 | **Low** | `RedisLock` renewal and release were GET-then-EXPIRE/DEL: if the lock expired in between, a server could renew or delete the lock another server had just taken, so two leaders could coexist. | Compare-and-act Lua scripts (`EVAL`). |
| 23 | **Low** | Ports of recovered Docker/Swarm containers were registered under the container id but released under the proxy id, so they leaked until the port range ran out. | Registered under the proxy id from the labels. |
| 24 | Info | `/admin/about` showed the process arguments, including secrets such as `--spring.data.redis.password=...`. | Values of arguments whose key names a password, secret, token, credential or key are hidden. |
| 25 | Info (Java same) | CSV usage statistics allowed formula injection (`=HYPERLINK(...)` as a user name). | Cells starting with `= + - @`, tab or CR get a leading `'` (OWASP). |
| 26 | Info | The WebSocket tunnel dropped any client chunk of 6 bytes or fewer starting with `0x8A`, which could corrupt a frame split by TCP. Pings were also injected into non-WebSocket upgrades (`h2c`). An app's own 503 was replaced by `app_crashed` even when the app was healthy. | Only the exact empty masked pong is swallowed, other upgrades are tunnelled as they are, and a healthy app's 503 passes through (`defaultResponseListener`). |
| 27 | Supply chain | 16 RustSec advisories in the lock file, including XSS fixes in `ammonia` (which sanitizes app descriptions) and five `rustls`/`rustls-webpki`/`webpki-roots` TLS issues. The CI `audit` job would fail. | Semver-compatible updates. The workflows now get least-privilege tokens, and the Docker build uses `--locked`. |

### Functional bugs fixed along the way

- **Startup deadline.** Apps had **5 s** to start instead of Java's 20 s. `container-wait-timeout` (per request) was used as the total deadline instead of `container-wait-time`.
- **Injected pages lost their last bytes.** The script injector never flushed its buffered tail, so HTML pages without `<head>`/`</body>` lost their last 7 bytes and never got the script.
- **App cookies lost their lifetime.** The middleware that makes the ShinyProxy cookie a browser-session cookie also stripped `Max-Age`/`Expires` from every cookie the apps set.
- **ECS `#{...}` values reset the extension.** An `ecs-*` boolean or number written as an expression would have reset the whole extension to its defaults. An invalid extension now logs an error instead of silently dropping all pod patches.

## Open findings (recommendations)

None of these is exploitable without an unusual deployment, and Java behaves the same way. Each needs a
new setting or would change how existing deployments behave, so they are left as recommendations.

| Severity | Finding | Recommendation |
| --- | --- | --- |
| Low | `X-Forwarded-For/-Proto/-Port` from the client are forwarded verbatim, and `absolute_url` trusts `X-Forwarded-Host` from any client. Trusting them only with `server.forward-headers-strategy` (as Spring does) would change the redirect URLs of every deployment behind an ingress that never set it. | A trusted-proxy setting, announced in the release notes. |
| Low (Java same) | No `Origin` check on WebSocket upgrades. SameSite=Lax protects the default setup, but not `same-site-cookie: None`. | An optional allow-list for `Origin`. |
| Low (Java same) | An app can still set a cookie with the name of the ShinyProxy session cookie (`Path=/`), which logs the user out or fixes the session. Filtering it would break Java apps that use their own `JSESSIONID`. | Name the ShinyProxy cookie differently from the apps' (a configurable cookie name). |
| Low | WebSocket tunnels have no idle limit. | An optional idle timeout. |

Checked and fine: ownership checks on every proxied request and WebSocket upgrade (no IDOR across all
API/proxy routes), no SSRF, no request smuggling (hyper), admin route matrix, template autoescaping and
HTML sanitizing, open-redirect protection, OIDC state/nonce/PKCE and JWT validation (algorithm confusion
blocked), LDAP filter/DN escaping, CSRF scope (same as Java), session fixation (the id is rotated on
login), parameter value validation, Docker/Kubernetes argument and label handling, SQL usage statistics
(bound values), and log-file paths.

## Feature parity with ShinyProxy 3.2.4

The implementation is close to a drop-in replacement for the common setups: Docker, Swarm or Kubernetes,
with simple, LDAP or OpenID login, used from the browser or from scripts.

**Implemented after the review**

- `POST /api/proxy/{specId}` (`ProxyController.startProxy`): starts an app and answers 201 once it is up,
  served under `/api/route/{proxyId}/`. Unlike Java, `max-instances` applies to it as well.
- HTTP Basic authentication (`http.httpBasic`) for `simple`, `ldap` and `webservice`, per request and
  without a session, as Spring Security 6 does. Failed attempts count as authentication failures.
- CORS for `proxy.api-security.cors-allowed-origins`.
- An expired session logs its user out: the apps with `stop-on-logout` stop and the logout is counted
  (in-memory sessions, and only when the user has no other live session on the server).
- `proxy.openid.logout-url` is evaluated as an expression (`id_token_hint=#{oidcUser.idToken.tokenValue}`).
- `proxy.template-path`: `assets/**` is served; Thymeleaf templates are refused at startup with the files
  listed, instead of rendering broken pages.
- `server.servlet.session.timeout` as the fallback of `spring.session.timeout`, the Java `resource-name`
  key, the MS-Office user-agent filter, and the actuator on the application port when
  `management.server.port` equals `proxy.port`.

These are the remaining verified differences, by impact:

**Missing**

1. Thymeleaf templates in `proxy.template-path` have to be converted to MiniJinja (refused at startup).
2. Redis Sentinel and TLS (refused at startup instead of ignored).
3. `RedisEventBridge`: container logs of apps started on another server are not collected, and `?watch=true` status requests on another server wait for their timeout. With Redis sessions, an expired session does not stop the apps of its user.
4. OpenID: `client-authentication-method` and `enforce-https-redirect-uri` are ignored; `getAttribute()` method calls on `oidcUser` are missing in expressions.
5. Smaller: Kubernetes pod events (`imagePullTime`/`containerScheduleTime` metrics, warnings in the log), `kubernetes-debug-patches`.

**Different without (previously) being documented**

- The cleanup of Kubernetes additional manifests only deletes Secrets, ConfigMaps, PVCs, Services and ServiceAccounts in the pod's namespace. Java deletes every labelled resource type in all app namespaces.
- After login, any saved HTML page is the redirect target; Java only returns to app pages.

**Documented gaps, confirmed**

SAML, S3 log storage and the issue-mail log attachments, InfluxDB usage statistics, `logging.requestdump`,
`usage-stats-attributes[].expression`, ECS cleanup and real-AWS validation, resuming with new parameters,
`SPRING_APPLICATION_JSON` and multi-document YAML, the Redis session format (not shared with Java),
histogram buckets, and the Redis health check.

The stale rows in `docs/COMPATIBILITY.md` were corrected: Redis sessions, rolling updates and shared
seats are implemented; the actuator is only on the management port; delegate-proxy removal works.
`README.md` no longer claims more than is implemented.
