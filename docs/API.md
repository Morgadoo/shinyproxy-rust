# Using the API from scripts and AI agents

Everything the web page does can be done with a few JSON requests: find an app, start it, use it, stop it.

## Contract

* **Authentication**: HTTP Basic with `simple`, `ldap` and `webservice`, or `Authorization: Bearer` with
  `proxy.oauth2.*`. It is checked for every request; there is no login step and no cookie to keep. Use an account
  (or client) of its own for an agent, with access to only the apps it needs.
* **Answers** are `{"status": "success" | "fail" | "error", "data": ...}`. Send `Accept: application/json`; a client
  that accepts `text/html` gets pages for errors.
* **The description** of all endpoints is at `/v3/api-docs` (OpenAPI 3) when `springdoc.api-docs.enabled: true` is
  set, which makes the API usable as a tool of an agent without any code.

| Status | Meaning | What to do |
| --- | --- | --- |
| 200, 201 | Done (201: an app was started) | |
| 400 | The request is wrong, or a limit is reached; `data` says which | Do not repeat it unchanged |
| 403 | No access, or there is no such app: the answer does not tell which. Below `/api/route/{id}/` also when the app was stopped | See with `GET /api/proxy` whether it still runs, otherwise ask the user |
| 410 `shinyproxy_authentication_required` | The credentials are missing or wrong | Do not repeat it: failed logins are limited |
| 410 `app_stopped_or_non_existent` | The app does not run (any more); from `/heartbeat/{id}` and `/app_proxy/{id}/` | Start it again |
| 429 | Too many logins or starts | Wait for the seconds in `Retry-After` |
| 503 `app_crashed` | The app does not answer and was stopped | Start it again, once |

## From start to stop

```sh
SP=https://shiny.example.com
AUTH="agent:$PASSWORD"

# which apps are there?
curl -s -u "$AUTH" "$SP/api/proxyspec"

# start one; the answer comes when the app is up (this can take a minute)
ID=$(curl -s -u "$AUTH" -X POST -H 'Content-Type: application/json' \
     -d '{"parameters": {}}' "$SP/api/proxy/01_hello" | jq -r .data.id)

# use it: everything below this path goes to the app
curl -s -u "$AUTH" "$SP/api/route/$ID/"

# which of my apps are running?
curl -s -u "$AUTH" "$SP/api/proxy"

# stop it
curl -s -u "$AUTH" -X PUT -H 'Content-Type: application/json' \
     -d '{"status": "Stopping"}' "$SP/api/proxy/$ID/status"
```

`GET /api/proxy/{id}/status?watch=true&timeout=30` waits for the next change of the status (10 to 60 seconds), so
there is no need to ask in a loop.

An app that nobody uses is stopped after `proxy.heartbeat-timeout`. Every request below `/api/route/{id}/` counts
as use; `POST /heartbeat/{id}` does as well, for an agent that is thinking.
