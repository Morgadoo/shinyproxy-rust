# Guide for AI agents (and new contributors)

ShinyProxy in Rust: a server that logs users in, starts a container per app and proxies HTTP and WebSockets to it.
It is a **drop-in replacement for the Java ShinyProxy 3.2.6**, so "what does Java do?" decides almost every
question about behaviour. To *use* a running server from an agent, read [docs/API.md](docs/API.md) instead.

## Layout

| Path | What is there |
| --- | --- |
| `crates/spel` | The expression engine for `#{...}`. No I/O |
| `crates/containerproxy` | The engine: `config`, `auth`, `backend` (docker, swarm, kubernetes, ecs, local), `service` (lifecycle, sharing, leader), `store` (memory, redis), `dataplane` (HTTP, WebSocket), `stat` |
| `crates/shinyproxy` | The binary: `web/router.rs` (routes, login, authorization), `web/apps.rs` (starting and proxying apps), `web/api.rs`, `web/protection.rs` (limits), `web/state.rs` (wiring) |
| `crates/testapp` | The app the tests start, and the load generator |
| `assets` | Templates (MiniJinja) and static files, embedded in the binary |
| `docs/COMPATIBILITY.md` | Every known difference from Java. **Update it when you add or remove one** |

## Commands

```sh
cargo build --workspace
cargo test --workspace                      # about 2 minutes to build, 1 to run; needs no services
cargo test -p shinyproxy --test parity      # one suite, seconds
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all
./scripts/license-header.sh --check         # every source file needs the header
cargo run -q -p shinyproxy --example config-docs > docs/CONFIGURATION.md   # after changing config/schema.rs
```

These need a service and are skipped (they pass!) without the variable: `SP_TEST_REDIS=1`, `SP_TEST_DOCKER=1` (first
`./scripts/build-test-image.sh`), `SP_TEST_K8S=1`, `SP_TEST_LDAP=1`. Run them when you touch that code. A release
build takes about 5 minutes; a debug build is enough for everything but measurements.

Run it: `cargo run -p shinyproxy -- --spring.config.location=application.yml`. With `container-backend: local` and
`container-cmd: ["target/debug/sp-testapp"]` no Docker is needed.

## Rules

1. **Java first.** Before you change a status code, a header, a JSON field, a label or a Redis key, find out what
   Java does. `crates/shinyproxy/tests/fixtures/parity/java-3.2.6.json` has the recorded answers of the real
   server; add a scenario in `crates/shinyproxy/src/parity.rs` and record it again (`docs/TESTING.md`) rather
   than editing the file.
2. **Per request means per request.** The code behind `/app_proxy/**` runs for every asset of every app. No lock
   that is held across an `await`, no blocking call, no walk over all apps or sessions, no copy of a `Proxy`. The
   lookups are at the top of `store/mod.rs`.
3. **Only an app that is `Up` gets a request** (`dataplane::resolve`): its port may belong to somebody else in
   any other state.
4. **Everything from a client is hostile**: also user names, time zones and headers. Use `util::for_log` in log
   messages, put a limit on what is kept in memory, and add the attack to `crates/shinyproxy/tests/abuse.rs`.
5. `unsafe` is forbidden. No `unwrap` on anything that depends on input.
6. A setting needs `config/settings.rs` *and* `config/schema.rs`, otherwise it is reported as unknown.

## Traps

* `Proxy` is a snapshot. After an `await` read it again from the store before you write it.
* Two time-outs sound alike: `container-wait-time` is how long an app may take to start,
  `container-wait-timeout` is one probe.
* An app of a pre-initialized container has a `target_id` that differs from its `id`.
* In the tests `sleep` is not a synchronisation; poll with a deadline, the CI machines are slow.
