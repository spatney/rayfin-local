# Architecture

This document explains how rayfin-local works and why it is built the way it is.
The [README](../README.md) covers how to use it, and [differences.md](differences.md) covers how it differs from Fabric.

## Overview

A Rayfin app is a TypeScript frontend that uses the Rayfin SDK (`@microsoft/rayfin-*`) to talk to a backend in Microsoft Fabric.
That backend has an auth service, a database behind a DAB-style GraphQL API, user data functions, connectors to Fabric data, and blob storage.
The Rayfin CLI's `rayfin dev` runs the frontend and the functions locally but still needs that backend deployed in a Fabric workspace.

rayfin-local replaces the deployed backend with one local process.
It reads the same project files the Rayfin CLI reads (`rayfin/rayfin.yml`, the entities in `rayfin/data`, the functions package) and serves every HTTP route the SDK calls, with the behavior of the real services.
The app is unchanged: the SDK receives a different URL, and everything behind it is local.

### Goals

- **Unmodified apps.** Rayfin SDK 1.36.x, 2.0.x and 2.1.x apps run with `rayfin-local serve`, without code or config changes.
- **Wire compatibility.** For every supported feature, the SDK sees the same status codes, headers, bodies and errors as from Fabric.
  The real SDKs 1.36.2, 2.0.0 and 2.1.0 are the oracles in tests.
- **No Fabric dependency** for the core services: auth, data, functions and storage run entirely on the machine.
- **Real data where needed.** Functions and connectors reach real Azure and Fabric resources, Fabric SQL databases included, with the developer's own identity.
- **A fast inner loop.** Schema changes migrate the database live, functions rebuild and reload, and Vite hot-reloads the UI.
- **One binary.** `cargo install` (or a release download) is the whole installation; Node.js is the only other requirement, and every Rayfin project already needs it.

### Non-goals

- Hosting apps for other people: rayfin-local is a single-developer tool that listens on loopback.
- Emulating Fabric's capacity, throttling, quotas, networking or tenant administration.
- Exact SQL-dialect parity: SQLite stands in for Fabric SQL, and [differences.md](differences.md) lists where they differ.
- Emulating the app's managed identity: tokens are always the developer's.

## Design principles

1. **The SDK's wire contract is the specification.**
   rayfin-local implements what `@microsoft/rayfin-*` 1.36.x, 2.0.x and 2.1.x send and expect, not the internals of the Fabric services.
   Where the SDK depends on a detail, such as 403 rather than 401 for a bad publishable key, or HTTP 200 envelopes for failed functions, rayfin-local reproduces it.
   The tests run the real SDK against rayfin-local.
2. **Run the project's own packages instead of reimplementing them.**
   Entity analysis uses the project's `@microsoft/rayfin-core`; functions run on its `@azure/functions` and `@microsoft/fabric-user-data-functions`; the frontend runs on its `vite` and `vite.config`; TypeScript compiles with its `typescript`.
   Small JavaScript helpers, embedded in the binary, drive these packages on the developer's Node.js.
   The behavior therefore follows the project's package versions, and decorator and policy semantics match the Rayfin CLI's exactly.
3. **Leave the project alone.**
   All state lives in `.rayfin-local/`, which carries its own `.gitignore`.
   Local settings reach Vite through the process environment rather than `.env` files.
   The only files written outside `.rayfin-local/` are files `rayfin dev` writes too: the app's build folder, the functions' `runtimemetadata.json` and their generated types (`src/types.ts`, `src/secrets.generated.ts`).
4. **Local and safe by default.**
   The backend listens on `127.0.0.1`, checks the `Host` header against DNS rebinding, and requires the publishable key, as Fabric does.
   Tokens and secret values are never logged.
   Because functions and connectors act with the developer's Azure identity, `serve` warns loudly when told to listen on anything but loopback.
5. **Independent feature crates.**
   Each service is a crate that returns an `axum::Router`.
   Feature crates see identity and tokens only through traits (`CallerResolver`, `TokenSource`), so each one is tested on its own with fakes.
6. **Fail loudly, with a fix.**
   Unsupported features answer explicitly (connector types the SDK can call but rayfin-local can't run answer 501 with guidance) instead of half-working.
   Unknown policy constructs are errors, not silently allowed.
   Errors say what to do: run `az login`, run `npm install`, restart with `--force-schema`.

## The big picture

```mermaid
flowchart LR
  browser["Browser: the app"]
  popup["Sign-in popup"]
  vite["Vite dev server :5173"]
  subgraph backend["Backend :7171 (rl-server)"]
    guards["CORS, publishable key, Host check"]
    auth["rl-auth: /api/auth/v1, JWKS, portal"]
    data["rl-graphql: /graphql"]
    fns["rl-functions: /functions/*"]
    conn["rl-connectors: /connector-invoke/*, /connectors/*/graphql"]
    store["rl-storage: /api/storage/*"]
  end
  db[(".rayfin-local/db.sqlite")]
  files[(".rayfin-local/storage")]
  host["Node function host"]
  broker["rl-tokens: TokenBroker"]
  creds["az CLI, Rayfin CLI login, RAYFIN_LOCAL_TOKEN_*"]
  pbi["Power BI"]
  fsql[("Fabric SQL databases, warehouses, SQL endpoints")]
  azure["Fabric and Azure APIs"]

  browser -- "pages, HMR" --> vite
  browser -- "SDK calls" --> guards
  vite -- "proxied routes" --> guards
  popup -- "/.rayfin-local/portal" --> guards
  guards --> auth & data & fns & conn & store
  auth & data & store --> db
  store --> files
  fns -- "TCP, JSON lines" --> host
  host -- "ctx.getDataClient()" --> guards
  host -- "ctx.Tokens" --> azure
  conn --> pbi
  conn -- "TDS, as the developer" --> fsql
  auth & fns & conn --> broker
  broker --> creds
```

## Repository layout

```text
crates/
  rayfin-local/    the binary: CLI, serve orchestration, live reload, the other commands
  rl-project/      project discovery, rayfin.yml, .env, package.json, rayfin-local.toml, .rayfin-local/
  rl-node/         Node.js discovery, embedded helpers, supervised process trees
  rl-model/        the app model built from @microsoft/rayfin-core's analysis; request identity
  rl-db/           SQLite, value codecs, entity DDL and migrations
  rl-graphql/      the DAB-compatible data API, and its T-SQL executor for SQL connectors
  rl-auth/         auth routes, JWTs, the sign-in portal, the Entra exchange
  rl-tokens/       Azure tokens for the developer (az CLI, Rayfin CLI, env)
  rl-functions/    functions build, metadata, Node host and invoke routes
  rl-connectors/   /connector-invoke (semantic models), /connectors/*/graphql (SQL, over TDS)
  rl-storage/      /api/storage on local files
  rl-frontend/     Vite dev server and static builds
  rl-server/       router composition and the request guards
js/                helpers embedded in the binary and run with the project's Node.js
tests/fixtures/    a fixture Rayfin app and functions package used by the tests
tests/e2e/         Playwright tests: the fixture app and the explorer app in a browser
docs/              this document, differences.md, development.md, embedding.md
```

## Crates

| Crate | Role | Depends on |
| --- | --- | --- |
| `rayfin-local` | The binary: CLI (`clap`), `serve` orchestration and supervision, live reload, the host contract (`--json`), the other commands. | All the crates below. |
| `rl-project` | Project discovery; `rayfin.yml`, `rayfin/.env`, `package.json`, `rayfin-local.toml`; the `.rayfin-local/` state folder. | |
| `rl-node` | Node.js discovery, embedded JS helpers (`Helper`, `run_helper`), supervised process trees (`ManagedChild`). | |
| `rl-model` | The app model (IR) built from `@microsoft/rayfin-core`'s analysis; `Caller` and `CallerResolver` (request identity). | |
| `rl-db` | The SQLite handle (`Db`), value codecs, entity DDL and schema migrations. | `rl-model` |
| `rl-graphql` | `/graphql`: DAB-compatible queries, mutations, aggregations and policies, compiled to SQL; the same front end over T-SQL for SQL connectors (`tsql`). | `rl-model`, `rl-db` |
| `rl-auth` | `/api/auth/v1/*`, JWKS, runtime settings, the sign-in portal, the Entra exchange; implements `CallerResolver`. | `rl-model`, `rl-db`, `rl-tokens` |
| `rl-tokens` | `TokenSource` and `TokenBroker`: Azure tokens for the developer; `Audience` scopes. | `rl-node` |
| `rl-functions` | Functions build and watch, `runtimemetadata.json`, the generated types (`types.ts`), the Node function host, `/functions/<name>/invoke`. | `rl-model`, `rl-node`, `rl-tokens` |
| `rl-connectors` | `/connector-invoke/<name>`: Power BI semantic models and Fabric IQ; `/connectors/<name>/graphql`: SQL connectors over their Fabric items (TDS); 501 for other types. | `rl-model`, `rl-tokens`, `rl-graphql` |
| `rl-storage` | `/api/storage/*` on the local file system, with `@blob` folder rules. | `rl-model`, `rl-db` |
| `rl-frontend` | The app's Vite dev server or static build, with the local Rayfin environment. | `rl-node` |
| `rl-server` | Router composition: `/rayfin.config.json`, CORS, publishable-key and Host checks, static hosting; `RouterHandle`, which live reload swaps routers through. | |

Two rules keep the feature crates independent of each other:

- Feature crates take `Arc<dyn rl_model::CallerResolver>` and `Arc<dyn rl_tokens::TokenSource>`, never the concrete auth or token types, so their tests use fakes.
- Each feature crate exposes an `axum::Router` with its state applied, and `rl-server` merges them.

## The life of `serve`

### Startup

1. Finds the project (`rayfin/rayfin.yml`) and opens `.rayfin-local/`, creating it on first use.
   `--reset` first deletes the database and stored files.
2. Finds Node.js 20 or later.
3. Binds the backend port and chooses the frontend port.
   Ports set by a flag or `rayfin-local.toml` must be free; remembered and default ports move to the next free one.
4. Opens `.rayfin-local/db.sqlite`, and creates the token broker and the auth service.
5. Starts three things at once, and stops the others when one fails:
   - Analyzes `rayfin/data` and `rayfin/storage` with the project's `@microsoft/rayfin-core` (`js/analyze.mjs`), as `rayfin dev db apply` does, and migrates the entity tables to the model.
     The analysis is cached in `.rayfin-local/cache/analysis.json` while its inputs are unchanged.
     Then it analyzes the SQL connectors' entities in `rayfin/connectors` (cached in `.rayfin-local/cache/connectors-analysis.json`).
   - Builds the functions and starts their host.
   - Starts the Vite dev server, or with `--static` builds the app.

   Their events still come in the documented order: the functions' wait for `schema` (`events::EventGate`), and `vite` for the backend.
6. Builds the router, waits for the backend's health route, reports the dev server and prints the banner.

### While running

`crates/rayfin-local/src/reload.rs` watches the project and applies its changes in place, on the same ports.
It waits for edits to settle (500 ms), and handles one change at a time.

- **Entity changes.** A watcher on `rayfin/data`, `rayfin/storage` and the files they import analyzes them again, migrates the database, and switches the data API to the new model without a restart.
  A new model also swaps in a new backend router (`rl_server::RouterHandle`), without a new `ready`, so that the control API checks and loads seed data against it.
  When the storage folders change, the storage service is rebuilt.
  A data package's build command (`services.data.buildCommand`) runs first, as at start, when the package's sources or the data settings in `rayfin.yml` change, and on request; its sources are followed from the moment `rayfin.yml` turns the data service on, so a save after a failed build or analysis tries again.
  A failed analysis, or a change that would lose data, keeps the previous model and says why.
- **Configuration changes.** `rayfin.yml` and `rayfin-local.toml` are read again and compared with what runs (`reload/changes.rs`).
  The services whose settings changed are rebuilt: the auth service takes its new settings in place (`AuthService::set_settings`, keeping users, sessions, the signing key and the sign-in identity), the data API, storage and connectors get new routers, and the functions are stopped and started again.
  A new `[auth] sign_in_as` switches the sign-in identity as the control API's `PUT /identity` does, unless `--sign-in-as` set it.
  The backend's router is then rebuilt and swapped in (`rl_server::RouterHandle`): the listeners keep running, and each request goes to the router current when it arrives.
  Changes that can't apply in place (where the frontend is, ports, the token source) are reported as needing a restart; a file that can't be read keeps the previous configuration.
- **SQL connectors.** Changes in `rayfin/connectors/` analyze the connectors' entities again and rebuild their routes.
- **Secret values.** Changes to `.rayfin-local/secrets.json` or the functions' `local.settings.json` restart only the function host, with the new values (`FunctionsService::restart_host`).
- **Function changes.** The functions package's `build:watch` script (or the build command, when it has none) rebuilds it, and its generated types are regenerated; the host restarts when the compiled output changes.
- **Frontend changes.** Vite's hot module replacement, as usual.
  When Vite stops by itself, `serve` starts it again on the same port, after 1, 2 and then 5 seconds, and gives up after a fourth stop within two minutes; a restarted Vite gets the run's sign-in secret too.

`reload::ReloadHandle` applies all of these on demand: the control API's `POST /reload` calls it.

### Shutdown

Ctrl+C stops the server, then every child process tree (Vite, the function host, watchers).
A second Ctrl+C exits at once.
With `--json`, the end of stdin stops `serve` the same way (see [Hosts](#hosts-serve---json)).

## Hosts (`serve --json`)

Programs such as Fabricator run `serve --json` as a child process; [embedding.md](embedding.md) is their contract, and its version is `events::CONTRACT_VERSION`.

- **Events.** `crates/rayfin-local/src/events.rs` defines every event and writes them to stdout, one JSON line each, under a lock and flushed; `stopped` is the last, and anything emitted after it is dropped.
  The same calls that print the human output emit events with `--json`: `ui::step`, `status`, `warn` and `error` become `log` events, tracing goes through `events::LogLayer`, and `ui::child_sink` turns child output into `log` events by label (`[vite]`, `[fn]`, `[build]`, ANSI codes stripped).
  The banner is replaced by `ready`; nothing else reaches stdout, and the human output is unchanged without `--json`.
- **Codes.** Warnings hosts act on go through `ui::warning` with a code (`sdk-unsupported`, `secret-missing`, …).
  Fatal errors are classified in `errors.rs`: an error tagged at the stage that failed (`errors::Coded`, which shows as the error it wraps), else the first error of a known type in the chain (`ProjectError`, `NodeError`, `SchemaError`, `FrontendError`, …), else `internal`.
- **Stopping.** A thread reads stdin until it ends (`shutdown::StopListener`); `serve` listens to it, and to Ctrl+C, from the start, so a host that gives up during a slow start stops it too.
- **Feature crates** report through hooks rather than knowing about events: `rl-functions` calls `FunctionsConfig::on_state` (building, ready, failed with the compiler's messages), the token sources handed to the functions and connectors report the audiences without a token (`azure-sign-in`), and which connector types run locally is decided in one place, `integrations::connector_runs_locally`.
  The auth service gets the token broker without that report: the developer identity signs in as the local developer account without a token, and says so in the log.
- **Live state.** `events::live()` keeps the last `ready`, `analysis`, `schema`, `functions` and `vite` events, with or without `--json`, for the control API's `GET /status`, which reads the identity, the served entities (`DataApi::model`) and the loaded functions (`FunctionsSlot`) as they are now: entity changes and function rebuilds bring no new `ready`.
- **Reloading.** A configuration change that applied emits `config-changed`, then a new `ready` (`commands::serve::ready_event`, as at startup).
  `ServeContext::reload` is the `reload::ReloadHandle` the control API's `POST /reload` calls.
- **Control API.** `control.rs` serves `/.rayfin-local/control/*` when `RAYFIN_LOCAL_CONTROL_TOKEN` is set: `main` takes the token from the environment before anything else runs, so no child inherits it, and `serve` checks it before starting.
  Its router is one of `commands::serve::Features::routers`, so it is built again, over the services that run then, each time live reload swaps in a new router.
  A guard layer answers only loopback peers that send no `Origin` and the token as a bearer token (compared as SHA-256 digests in constant time).
  The handlers use the services' own APIs: `rl-auth` for users, sessions and the sign-in identity, `rl-graphql`'s `admin` module for rows (formatted by the data API's SQL), and `rl-storage`'s `admin` module and `rl_storage::clear` for stored files.
  The seed routes go through `seed.rs`, which reads and checks `rayfin/seed`, then writes every row (`rl_graphql::admin::replace_rows`) and stored file record (`rl_storage::admin::Replacement`) in one transaction, with the files' bytes copied before it and the replaced bytes deleted after it commits.
  `POST /reload` goes through `control::ReloadTrigger`, which `reload::ReloadHandle` implements; its failures answer with the code `errors::HostError::classify` gives them (`config-invalid`, `analysis-failed`), or `stopping` (`reload::Stopping`).

## Requests

`rl-server` puts these in front of every feature route:

- **CORS** for loopback origins on any port and the app's `allowedRedirectUris`, without credentials; never for `/.rayfin-local/control/*` and `/.rayfin-local/dev/*`, which are for programs, not pages.
- **The publishable key:** `/api/*`, `/graphql`, `/functions/*`, `/connector-invoke/*` and `/connectors/*` need `X-Publishable-Key`.
  A missing or wrong key is 403, never 401, which would make the SDK refresh and then sign the user out.
  The JWKS, `/api/projectRuntimeSettings`, `/rayfin.config.json`, `/.rayfin-local/*` and static files are exempt.
- **The Host check** (DNS-rebinding protection): the `Host` header must name the listening host or a loopback name, unless the backend listens on a wildcard address such as `0.0.0.0`.
- A JSON 404 for unknown routes, and request logs at debug level, without headers or bodies (signed storage URLs are redacted).

### Request identity

`rl-auth` implements `CallerResolver`: it verifies the request's bearer token (an ES256 JWT it issued) and returns a `Caller` with its role (`anonymous` or `authenticated`) and claims.
The data API, storage, functions and connectors all identify the caller this way.

## Auth

- Users are local accounts with argon2id password hashes, in `db.sqlite`.
- Access tokens are ES256 JWTs shaped like the real service's, signed with keys in `.rayfin-local/keys/` and published at `/.well-known/jwks.json`.
- Sessions are refresh-token families: each refresh rotates the token, and sign-out ends the family.
- A password sign-in for an unknown email creates the account when sign-up is allowed (`[auth] auto_create_users`, on by default), because the 1.36.2 SDK's `MockAuthService` pattern can't reach its sign-up fallback.
- "Continue as &lt;you&gt;" and the Entra exchange (`/api/auth/v1/brokered/token`) verify an Entra token against Microsoft's signing keys and sign in a local user keyed by the token's object id.
  "Continue as" uses the developer's own Power BI token from the token broker, and both are on only when the backend listens on loopback.

### Automatic sign-in

Apps with `rayfinLocalDev({ autoLogin: true })` ask their dev server for `GET /.rayfin/dev/session-token`, whose middleware would sign in with Entra through the Rayfin CLI.
Under rayfin-local, the sign-in identity answers instead:

- `serve` makes a random secret for the run and gives it only to `js/vite-dev.mjs` (`RAYFIN_LOCAL_SIGN_IN_SECRET`), which takes it out of its environment before the app's Vite config loads.
- Its `rayfin-local:sign-in` plugin is a `pre` plugin, so its middleware comes before `rayfinLocalDev()`'s; it applies the same checks (a loopback peer, no foreign `Origin`) and asks the backend's `GET /.rayfin-local/dev/session-token` with the secret.
- `rl_auth::AutoSignIn` holds the identity (`--sign-in-as`, `[auth] sign_in_as`, then the control API's `PUT /identity` or a new `[auth] sign_in_as` while serving), and the route issues a session for it, as a sign-in would.
  Live reload changes the auth service's settings in place, so the identity, the secret and the developer's account stay.
- `developer` is the Entra user of a Power BI token that the broker gets without a prompt (`TokenSource::token_silently`: the environment, its cache, the Azure CLI, or the Rayfin CLI's cache), signed in as "Continue as" does; without one, `developer@example.com`.
  Without an Azure sign-in, asking takes a second or more, so after a failure it asks again only after five minutes or a switch of the identity.
- Switching the identity revokes every session while it holds the identity's write lock, so no session for the old identity is issued during the switch.
- Pages keep the SDK's session in their origin's `localStorage`, and the dev server's port serves other apps over time, so the `rayfin-local:session-stamp` plugin puts a script first in each page (`js/session-stamp.mjs`): it removes the SDK's stored session when the origin's stamp isn't the backend's, `<appId>:<sessionEpoch>`, which the plugin asks `GET /.rayfin-local/dev/session-stamp` for with the secret, for each page.
  The epoch is a random value in the database (`_rl_auth_session_epoch`), replaced whenever every session is signed out (`sessions::revoke_every_session`, for identity switches and data resets); a new database (`--reset`) comes with a new one.

### "Sign in with Fabric"

The sign-in portal at `/.rayfin-local/portal` is the app's `fabricPortalUrl`, so `ensureSignedInWithFabric` opens it in its popup instead of the Fabric portal.
The page runs the same handshake as Fabric's brokered sign-in:

```mermaid
sequenceDiagram
  participant App as App (Rayfin SDK)
  participant Popup as Popup: /.rayfin-local/portal
  participant API as rayfin-local backend

  App->>Popup: open secureItemEmbed?workspaceId&itemId&extensionPath=/brokeredauth
  Popup->>App: postMessage brokeredAuth.ready
  App->>Popup: postMessage challenge {returnOrigin, codeChallenge (S256), state}
  Popup->>API: POST portal/api/challenge (check the challenge and return origin)
  Note over Popup: With a sign-in identity, the page signs in as it (portal/api/identity);<br/>with none, the user signs in, signs up, or chooses "Continue as"
  Popup->>API: POST portal/api/identity, signin, signup or entra (with the challenge)
  API-->>Popup: one-time handoff code
  Popup->>App: postMessage handoff {handoffCode, state}
  App->>API: POST /api/auth/v1/token (authorization_code, codeVerifier)
  API-->>App: access token and refresh token
```

The return origin must be a loopback origin or one of the app's `allowedRedirectUris`.
Handoff codes are single-use and short-lived, and are bound to the PKCE challenge, the return origin and the user.
Signing in as the identity, like "Continue as", needs a loopback `Host`, which DNS rebinding cannot fake, and holds off a switch of the identity while it issues the code.
The SDK doesn't notice a popup closed by the user, so the page sends `access_denied` when it is cancelled or closed.

### Embedded sign-in

Apps that call `initEmbeddedAuth` sign in only inside a Fabric frame: Fabric loads them with `?fabricEmbedded=true` and answers their `fabric-auth` bridge requests.
`/.rayfin-local/portal/embed` plays that host.
The developer signs in on the host page first; the server then keeps a host session (a random token, stored hashed, in memory, for 12 hours), and the page frames the app.
Each `auth.requestHandoff` from the frame (a PKCE challenge, the app's origin and a state) is answered at once with a one-time handoff code for the host's user, which the app redeems at `/api/auth/v1/token` as in the popup flow.
Answering at once matters: the SDK gives the host 30 seconds, too little to wait for someone to type a password.
The page accepts messages only from the framed app's window and origin, the app's origin must pass the same check as a return origin, and its CSP allows only that origin in frames.

## Data

1. `js/analyze.mjs` compiles `rayfin/data` with the project's TypeScript and runs `@microsoft/rayfin-core`'s analyzer and DAB config generator.
2. `rl-model` turns that output (entities, the DAB config with its `x-schema`, policy ASTs, storage folders) into the app model.
3. `rl-db` derives the SQLite schema from the model, stores it, and migrates by diffing the stored schema against the new one.
   Additive steps run in place; other steps rebuild the table; steps that would lose data are refused unless forced.
   Losses are counted on the actual rows, inside the migration's transaction.
4. `rl-graphql` builds the schema DAB would generate, validates documents with Hot Chocolate's rules and messages, and compiles each root field into one parameterized SQL statement that builds its JSON.
   `@role` policies become SQL predicates with the caller's claims bound as parameters.

SQLite stores values the way the SDK observes them from Fabric SQL: case-insensitive text comparison (ASCII), lowercase UUID text with v4 defaults, fixed-width UTC timestamps, JSON booleans, and `@set` enums as `CHECK` constraints.
Decimals are stored as `REAL`, so they lose precision beyond about 15 significant digits.

## Frontend

### Dev mode (default)

`rl-frontend` runs `js/vite-dev.mjs` with the project's Node.js in the frontend folder (`services.staticHosting.path`, else the project root):

```text
node vite-dev.mjs --root <frontend dir> --host <host> --port <port> --backend <backend origin>
```

The helper starts the app's own `vite` package with its config and plugins, on exactly the chosen port, and adds one plugin, `rayfin-local:shim` (and, for [automatic sign-in](#automatic-sign-in), `rayfin-local:sign-in`):

- It always proxies `/.well-known/*` and `/.rayfin-local/*` to the backend.
- When the app's Vite config doesn't use `rayfinLocalDev()` (`@microsoft/rayfin-local-dev/vite`), it also does what that plugin does: it serves `/rayfin.config.json` with the dev server's origin as `apiUrl`, and proxies `/api`, `/graphql`, `/connector-invoke`, `/connectors` and `/functions` to the backend.

The local values reach the app through Vite's process environment, which beats the app's `.env` files in Vite's `loadEnv`; no file is written.
Each value is set under its `RAYFIN_PUBLIC_*` name, which `rayfinLocalDev()` reads, and its `VITE_*` name, which the app reads:

| Variables | Value |
| --- | --- |
| `RAYFIN_PUBLIC_API_URL`, `VITE_RAYFIN_API_URL`, `VITE_RAYFIN_BASE_URL` | The backend origin, such as `http://localhost:7171/`. |
| `RAYFIN_PUBLIC_PUBLISHABLE_KEY`, `VITE_RAYFIN_PUBLISHABLE_KEY` | The local publishable key (`pk-local-…`). |
| `RAYFIN_PUBLIC_FUNCTIONS_URL`, `VITE_RAYFIN_FUNCTIONS_URL` | `<backend>/.rayfin-local/functions`. |
| `RAYFIN_PUBLIC_PORTAL_URL`, `VITE_FABRIC_PORTAL_URL` | `<backend>/.rayfin-local/portal`, the sign-in page. |
| `RAYFIN_PUBLIC_WORKSPACE_ID`, `VITE_FABRIC_WORKSPACE_ID` | The workspace id from `rayfin/.env`, else a local one. |
| `RAYFIN_PUBLIC_ITEM_ID`, `VITE_FABRIC_ITEM_ID` | The item id from `rayfin/.env`, else a local one. |
| `RAYFIN_PUBLIC_TENANT_ID`, `VITE_FABRIC_TENANT_ID` | The tenant id from `rayfin/.env`, else empty. |
| `RAYFIN_PUBLIC_FRONTEND_PORT`, `VITE_PORT` | The dev server's port. |
| The project's other `RAYFIN_PUBLIC_*` values | Mapped as `rayfin env --framework vite` maps them (`RAYFIN_PUBLIC_FOO` → `VITE_RAYFIN_FOO`). |

`rayfinLocalDev()` rewrites `/functions/<name>/invoke` and `/.rayfin/api/<name>` to `<RAYFIN_PUBLIC_FUNCTIONS_URL>/api/<name>`, which the backend serves at `/.rayfin-local/functions/api/<name>`.

### Static mode (`--static`)

`rl-frontend` runs `services.staticHosting.buildCommand` (default `npm run build`) in the platform shell, in the frontend folder, with the same environment.
The output folder (`services.staticHosting.folder`) must then hold the index document (`indexDocument`, default `index.html`).
With `--reuse-build`, an output folder that already holds it is served as it is, without running the build command, so it keeps the values it was built with.
`rl-server` serves it from the backend origin with an SPA fallback, and `/rayfin.config.json` gives the backend origin as `apiUrl`, so the app and the API share one origin.

## Functions

`rl-functions` runs the app's functions package as the Azure Functions Node.js worker would, without Azure Functions Core Tools.

- **Build.** One build with `services.functions.buildCommand` (default `npm run build`) in the functions folder, then `npm run build:watch` when the package has that script, as `rayfin dev` does.
  Without `build:watch`, source changes rerun the build command.
- **Metadata.** `@microsoft/fabric-user-data-functions` registers functions from `runtimemetadata.json` in the package folder, which lists each `udf.func(...)` with its parameters and the audiences of its `RayfinContext` annotation.
  `js/udf-metadata.mjs` regenerates it when the sources change, byte for byte as `rayfin dev` writes it, and only writes it when its content changes, so a project that commits the file sees only the changes `rayfin dev` would make.
  When the worker and the project's Rayfin CLI are 2.x, the CLI generates it, as its `generateFunctionsTypes` does: schema 3.0, which also lists each function's `capabilities` and, when `rayfin.yml` declares `services.auth.dynamicClaims`, the `udf.authClaims` provider.
  Otherwise the helper writes schema 2.0 with the package's own TypeScript type checker: the Rayfin CLI 1.36 output, with context parameters typed as `RayfinContext` for a 2.x worker.
- **Types.** `src/types.ts` (the `AppFunctionsSchema` that types `client.functions.<name>.invoke(...)` in the frontend) and `src/secrets.generated.ts` (the secret names that type `ctx.Secrets`) are regenerated after the first build, after each source change and when the secrets change, as `rayfin dev` regenerates them.
  After the first build, that happens in the background once the host has loaded `runtimemetadata.json`: nothing waits for the types.
  As in `rayfin dev`, `src/secrets.generated.ts` is also regenerated before the first build, which fails on handlers that read `ctx.Secrets.<NAME>` without it.
  `js/functions-types.mjs` runs the project's own Rayfin CLI's `generateFunctionsTypes`, whose output depends on the CLI's version.
  It writes `runtimemetadata.json` too: on SDK 2, rayfin-local generates that file with the same CLI, so the CLI's stays; otherwise the helper puts back the one rayfin-local wrote.
  A failure leaves the files as they were, and is reported (`typesError` on the `functions` event, a `functions-types-failed` warning) until a generation succeeds.
  A generation that would change nothing is skipped: stamps in `.rayfin-local/cache` (`functions-types.stamp.json`, `functions-secrets.stamp.json`) remember what the last one read (the CLI, `rayfin/rayfin.yml` and `rayfin/.env`, the sources and the installed packages) and what the files held after it.
- **Host.** `node function-host.mjs --entry <main>` runs in the functions folder, with the package's `local.settings.json` `Values` in its environment.
  It provides `@azure/functions-core`, the module the worker injects, then imports the package's entry point, so the app's own `@azure/functions` and `@microsoft/fabric-user-data-functions` register the functions.
  It announces `@@rayfin-local:ready {"port":N}` (or `load-error`) on stdout, and takes requests on `127.0.0.1:<port>`: one TCP connection per request, one JSON line each way (`describe`, `invoke`, `shutdown`), each carrying a per-process secret.
  `crates/rl-functions/src/host.rs` documents the protocol in full.
- **Environment.** `RAYFIN_API_URL` and `RAYFIN_PUBLISHABLE_KEY` point at rayfin-local, and `IsLocal` is `false`, so failed functions still answer HTTP 200 envelopes as deployed.
- **Supervision.** The host restarts when the compiled output changes; requests that arrive meanwhile get 503 with `Retry-After`.
  `--inspect[=PORT]` starts it with the Node.js inspector on `127.0.0.1`.

### An invocation

```mermaid
sequenceDiagram
  participant App as App (Rayfin SDK)
  participant API as rayfin-local backend
  participant Broker as TokenBroker
  participant Host as Node function host
  participant Azure as Azure and Fabric APIs

  App->>API: POST /functions/getBacklog/invoke (bearer token, JSON arguments)
  API->>API: resolve the caller, find the function and its audiences
  API->>Broker: token for each audience (ADO, AzureAI, Fabric, ...)
  Broker-->>API: the developer's tokens (cached per scope)
  API->>Host: invoke {function, body, headers, FabricItem bindings}
  Host->>Host: the app's @azure/functions and fabric-user-data-functions run the handler
  Host->>Azure: ctx.Tokens.ADO ... (as the developer)
  Host->>API: ctx.getDataClient() calls /graphql as the caller
  Host-->>API: the HTTP response
  API-->>App: 200 {functionName, invocationId, status, output, errors}
```

Each invocation runs through the library's own invocation model (`getArguments`, hooks, `invokeFunction`, `getResponse`), so the `HttpRequest`, the `InvocationContext` and the response come from the app's packages.
The host gets the caller's `Authorization` and `x-ms-rayfin-info` (the local backend's URL, the publishable key and the caller's token), so `ctx.getDataClient()` calls the local data API as the caller.
`x-ms-rayfin-secrets` carries the declared secrets.
For each audience the function declares, `rl-functions` mints a token from the `TokenSource` and passes it as the function's `FabricItem` input binding, which `ctx.Tokens.<Audience>` reads.
A missing token doesn't fail the invocation: reading that audience's token throws in the function, and `serve` logs why the token is missing.

## Connectors

`rl-connectors` looks up the connector in `rayfin.yml` and checks the operation is declared, in the deployed route's order.
For `fabric-semanticmodel`, it requires a signed-in caller, gets a Power BI token from the `TokenSource`, and sends the query to Power BI's `executeDaxQueries` the way the SDK's direct path does, streaming the Arrow answer back unchanged.
Like the SDK since 2.0, it queries the model's own route (`/v1.0/myorg/datasets/{item}`), so Read and Build on the model are enough: Power BI turns down the workspace's route (`/groups/{workspace}/datasets/{item}`) for someone with no role in the workspace.
Power BI refuses `executeDaxQueries` to tokens without a dataset scope (Azure CLI tokens), so those queries go to `executeQueries` and come back in the JSON envelope the SDK also accepts, with each column's type read from its values, as `executeQueries` sends none.
When Power BI turns the token down altogether (401), the query is retried once with another sign-in's token (`TokenSource::another_token`, below); a 401 that remains has a hint that says how to consent to the Rayfin CLI querying Power BI.
Failures come back in the envelope the SDK's normalizer reads, so the app sees the same `QueryError`s as on Fabric.

For `fabriciqmcp`, each `executeQuery` carries one MCP request from the Rayfin 2.x SDK.
The app user must sign in. The backend sends only the JSON-RPC message, the SDK's routing and conversation metadata and the required transport headers to Microsoft's Fabric IQ endpoint, using the developer's `Fabric` token.
The SDK's routing selects the toolset with `AskPowerBI`, unlike the default Fabric IQ toolset.
The reply is a JSON envelope containing the upstream status, selected response headers and the complete JSON or event-stream body as text (5 MiB including the envelope).
The backend never replays requests, even on a 401. The SDK manages history, polling and cancellation.

SQL connectors (`fabric-sqldatabase`, `fabric-warehouse`, `fabric-sqlanalytics`) answer `/connectors/<name>/graphql` with the GraphQL API `rayfin up` would deploy for their entity classes:

- At startup, and again when they change, the binary analyzes `rayfin/connectors/<name>/` with the project's `@microsoft/rayfin-core` (`js/analyze.mjs` in connectors mode), completes each model with the connector's `metadata.json`, and limits its grants to the connector's `operations`.
- `rl-graphql`'s front end (parsing, validation, planning, policies) runs on that schema, and its `tsql` module turns each root field into one T-SQL statement and runs it on a `SqlBackend`.
- `rl-connectors` implements `SqlBackend` over TDS (`tiberius`, rustls on ring, vendored with Fabric fixes in `vendor/tiberius`) with a small pool, after finding the item's server and database through the Fabric REST API; both calls use the developer's tokens.

[sql-connectors.md](sql-connectors.md) is the design in full.
Other connector types answer 501.

## Storage

`rl-storage` serves the routes of the 1.36.2 `StorageFolderClient` on files under `.rayfin-local/storage`, with the app's `@blob` folder rules.
Files are stored under random ids; their paths and metadata live in SQLite tables.
Uploads and downloads go through signed URLs under `/.rayfin-local/storage/`, whose HMAC token is the credential.

## Token broker

`rl-tokens`' `TokenBroker` implements `TokenSource`: a token for a scope, for the developer's identity.

1. `RAYFIN_LOCAL_TOKEN_<AUDIENCE>`, read at startup, wins for its audience.
2. Otherwise the mode (`--token-source`) picks the providers:
   - `az`: `az account get-access-token --scope <scope> [--tenant <tenant>]`.
   - `rayfin`: `js/rayfin-token.mjs`, which calls `getAuthenticatedToken` from the project's `@microsoft/rayfin-cli/auth`.
     It serves tokens from the Rayfin CLI's cache (`rayfin login`) and may sign in interactively, which the broker waits up to 180 seconds for.
   - `auto`: the Azure CLI, then the Rayfin CLI.

Tokens are cached per scope in memory and reused while they have more than 5 minutes left.
Concurrent requests for a scope share one fetch, and different scopes are fetched in parallel.
A request for an audience's default scope gets the audience's `[tokens.scopes]` override when there is one.
In `auto` mode, `another_token` replaces a token a service turned down with the Rayfin CLI's: requests whose token was refused share one sign-in, the scope's later tokens come from the Rayfin CLI first, and only the first replacement may prompt (later ones use the CLI's cached sign-in), so a developer who doesn't finish signing in isn't asked again on every request.
Failures carry a hint, such as running `az login` or switching the token source for a consent error.
The broker also reports whose tokens these are, from a Power BI token, for `rayfin-local doctor` and the sign-in page.

## Node helpers and processes

The JS helpers in `js/` are compiled into the binary (`include_str!`) and written to `.rayfin-local/cache/js/<name>-<hash>.mjs` before they run; see [`js/README.md`](../js/README.md).
They run on the developer's Node.js with the project folder as the working directory, so they use the project's own packages.
One-shot helpers (`analyze`, `udf-metadata`, `rayfin-token`) take a JSON input file and write a JSON output file (`run_helper`); long-running ones (`function-host`, `vite-dev`) announce readiness on stdout.

Child processes (Vite, the function host, builds and helpers) run in supervised process trees: a job object on Windows and a process group on Unix.
Stopping one asks it to close (Ctrl+Break or SIGTERM), then kills what is left of its tree after a few seconds.
A child that exits by itself releases its tree, so a browser it opened, for example for an interactive sign-in, stays open.
Their output goes to `serve`'s output, prefixed with a label such as `[vite]`, `[fn]` or `[build]` (with `--json`, as `log` events).

## Security model

rayfin-local is a development tool for one person, but it holds the keys to that person's Azure identity, so it is careful about who can reach it:

- **Loopback by default.** The backend, the function host and the Vite dev server listen on `127.0.0.1`.
  `--host` with another address prints a warning: anyone who can reach the backend and sign up can run the app's functions and connectors, which act as the developer.
- **DNS rebinding.** The `Host` check stops web pages on other origins from reaching the backend through a rebound DNS name; CORS only allows loopback origins and the app's `allowedRedirectUris`.
- **"Continue as"** signs in as the developer only when the request comes to a loopback host.
- **The sign-in page's endpoints** answer only the page itself: they need its CSRF token and an `Origin` equal to the portal's own.
- **The control API and automatic sign-in** answer only loopback requests that carry a secret: the host's control token, or the run's sign-in secret, which only the Vite runner gets.
  The control API refuses any request with an `Origin`, and CORS allows neither.
- **The function host** listens on a random loopback port and refuses requests without its per-process secret.
- **Secrets and tokens** are never logged; request logs omit headers and bodies, and signed storage URLs are redacted.
  Helper results, which can carry access tokens, are deleted as soon as they are read (and on Unix live in a folder only the user can open).
- **State** in `.rayfin-local/` is ignored by git; it holds password hashes, signing keys and secret values.

## Extending rayfin-local

- **A new connector type.** Add a module to `rl-connectors` beside `semantic_model.rs` and `sql/`, dispatch to it on the connector's `type` in `invoke.rs`, and add the type to `rl_connectors::runs_locally`.
  Get tokens from the `TokenSource`, return failures in the shapes the SDK's normalizer reads, and update the support table in [differences.md](differences.md).
- **A new route.** Add it to the owning feature crate's router.
  Routes the SDK calls without a publishable key belong in that crate's exempt list (as `rl_auth::PUBLISHABLE_KEY_EXEMPT_PATHS` does for auth).
- **A new Node helper.** Add the script to `js/`, declare it with `rl_node::Helper::new(name, include_str!(...))` in the crate that uses it (with the modules it imports, written next to it by `rl_node::materialize_bundle`, as for `vite-dev.mjs`), and run it with `run_helper` (one-shot) or `ManagedChild` (long-running).
- **A new SDK version.** Compare its wire contract with 1.36.2 (routes, bodies, headers, error shapes), update the version check in `rl-project`, and run the conformance tests and the e2e suites with the new packages.
  The analysis runs the project's own `@microsoft/rayfin-core`, so changes to the analyzer's output show up as `rl-model` parse errors and in its golden tests.

## Testing

- **Unit and integration tests** in each crate (`cargo test --workspace`): the GraphQL compiler, policies, migrations, auth flows, storage and the token broker run against SQLite and fakes.
- **SQL connectors** against a real SQL Server (`rl-connectors`' `sql_server.rs` and `sql_sdk.rs`, with `RAYFIN_LOCAL_TEST_MSSQL`; CI runs them in a SQL Server container), and their T-SQL on a fake database (`rl-graphql`'s `tsql.rs`).
- **SDK conformance**: the `sdk.rs` tests of `rl-auth`, `rl-graphql` and `rl-storage`, `rl-connectors`' `sdk_decode.rs` and `rl-functions`' `host.rs` drive rayfin-local with the real `@microsoft/rayfin-*` 1.36.2 packages from the fixture app, and skip when Node.js or the packages are missing.
- **The host contract**: `crates/rayfin-local/tests/host_contract.rs` runs the built binary: `version --json`, fatal errors of `serve --json`, and a `serve --json` of the fixture app from its events to the end of stdin (it skips without the fixture's packages).
  `control_api.rs` drives the control API and automatic sign-in of the fixture app the same way.
- **Live reload**: `crates/rayfin-local/tests/live_reload.rs` runs `serve --json` on a copy of the fixture app: `rayfin.yml` edits applied on the same ports, a data package built before its entities are analyzed again, `secret set` restarting the function host, Vite started again after it is killed, and the control API, its `POST /reload` and automatic sign-in across changes, with seed data checked against the entities served now.
- **End to end**: Playwright drives the fixture app in `tests/e2e` (sign-in popup, data, functions, storage, stale sessions) and, optionally, the explorer app.

[development.md](development.md) has the commands.
