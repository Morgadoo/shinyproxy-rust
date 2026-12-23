# Running a public server

What to set, and what to put in front of ShinyProxy, when anybody on the internet can reach it. The findings
behind this page are in [SECURITY_REVIEW.md](SECURITY_REVIEW.md); every attack in the table below is a test in
`crates/shinyproxy/tests/abuse.rs`.

## The short version

```yaml
server:
  # the reverse proxy sets X-Forwarded-For, so limits count per visitor (see "Which client is it?")
  forward-headers-strategy: native
  secure-cookies: true

proxy:
  authentication: openid            # or ldap, simple with bcrypt hashes, ...
  max-total-instances: 200          # what the machines behind it can really run
  default-max-instances: 1
  max-app-starts-per-minute: 5
  default-proxy-max-lifetime: 480   # minutes
  container-log-path: /var/log/shinyproxy
  docker:
    internal-networking: true       # no published ports on the host

management:
  server:
    address: 127.0.0.1              # metrics carry user names
```

Every app also needs `container-memory-limit` and `container-cpu-limit`: without them one app can take the
whole machine.

## What the server does by itself

| Against | Protection | Setting |
| --- | --- | --- |
| Guessing passwords (login form and HTTP Basic) | 10 failed logins per client and user in five minutes, and ten times that per client over all users; then `429` with `Retry-After`, or a message on the login page. The password is not checked any more, also not a right one | `proxy.max-failed-logins`, `-1` turns it off |
| Password hashes as a way to use up the CPU | At most half of the cores check hashes; public pages never do | |
| Starting apps without end | Off by default, because a class behind one address starts its apps at the same time. `429` with `Retry-After` | `proxy.max-app-starts-per-minute` |
| More containers than allowed | The limits hold for parallel starts and for starting and stopping in a loop | `proxy.max-total-instances`, `max-instances` |
| Filling the memory with sessions | 50 000 sessions in memory; the ones nobody came back to go first, then the least recently used | `proxy.max-sessions` |
| Holding connections open | 30 seconds for the first bytes, the headers and the body of a request to ShinyProxy itself. The traffic of the apps has no limit | |
| Mail through the issue form | 10 reports per user and client in five minutes | |
| Large requests | 2 MB for requests to ShinyProxy itself | |

`proxy.authentication: none` without `max-total-instances` or `max-app-starts-per-minute` logs a warning:
every visitor is a new user there, so `max-instances` does not limit anybody.

## Which client is it?

Behind a reverse proxy every connection comes from the proxy. Set `server.forward-headers-strategy: native` when
your reverse proxy sets or appends to `X-Forwarded-For`; the last address in it that is not private is the client,
so what a client puts there itself has no effect. **Do not** set it when clients can reach ShinyProxy directly.

Without the setting a connection from a private address counts as "somebody behind a proxy". The limits per user
still work, but they are shared by everybody: somebody who tries passwords for `jack` keeps the real Jack from
logging in for up to five minutes. The limits per client are not applied then.

The counts are kept per server, not in Redis.

## In front of the server

Leave to the reverse proxy what it does best: TLS, a limit on requests and connections per address, and the
decision who may connect at all.

```nginx
limit_req_zone  $binary_remote_addr zone=requests:20m rate=50r/s;
limit_conn_zone $binary_remote_addr zone=connections:20m;

server {
    listen 443 ssl;
    http2 on;

    location / {
        limit_req  zone=requests burst=200 nodelay;
        limit_conn connections 100;

        proxy_pass http://127.0.0.1:8080;
        proxy_http_version 1.1;
        proxy_set_header Host              $host;
        proxy_set_header Upgrade           $http_upgrade;
        proxy_set_header Connection        $connection_upgrade;   # see the nginx documentation of `map`
        proxy_set_header X-Forwarded-For   $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_read_timeout 1h;                                     # WebSockets
    }
}
```

With `spring.session.store-type: redis` the sessions live in Redis, where `proxy.max-sessions` does not apply. The
limit on requests above bounds them; also give Redis a `maxmemory` and an alert on it. Use a Redis of its own for
ShinyProxy, with a password, in a private network.

## Around the apps

The apps are the largest risk: they often run code of their users.

* **Networks.** On the default bridge of Docker every container can reach the port of every other one directly,
  without ShinyProxy in between and with any `X-SP-UserId`. Use `internal-networking: true` with a
  `container-network`, and set `"icc": false` in the `daemon.json` of Docker. In Kubernetes use a
  `NetworkPolicy` that only admits ShinyProxy.
* **Privileges.** Set `"no-new-privileges": true` and a default `pids` limit in `daemon.json`, or a restricted
  `securityContext` through `kubernetes-pod-patches`. Do not use `privileged`.
* **The Docker socket.** Whoever controls it is root on the machine, and ShinyProxy needs it. Give the
  container of ShinyProxy a socket proxy that only allows the container, image and network endpoints, or use
  Kubernetes.
* **One origin.** All apps share the origin of ShinyProxy, so a script of one app can use the session of whoever
  opens it. Administrators should not open apps they do not trust with their administrator account. The server
  keeps apps from installing a service worker outside of their own path and from clearing the site data.

## Known limits

* A single address that opens many connections is only limited by the number of open files (raised to the
  hard limit at the start); `limit_conn` is the place for it.
* The limits are per server. Behind a load balancer an attacker gets them once per server.
* There is no second factor and no account lock beyond the five minutes; use an identity provider for that.
