# Configuration API

Runtime configuration resolves with environment values taking precedence over encrypted setup values.

## Setup Environment

| Variable | Required | Description |
| --- | --- | --- |
| `IRONLOOM_CONFIG_KEY` | Yes | Base64-encoded 32-byte key material. Required before setup inputs are shown. |
| `IRONLOOM_INSTALLER_TOKEN` | Yes | Operator-generated token required to submit setup changes. |
| `IRONLOOM_STATE_ROOT` | Yes | State root for `.ironloom` data and encrypted setup storage. |

## Runtime Environment

| Variable | Required For Readiness | Description |
| --- | --- | --- |
| `IRONLOOM_PUBLIC_URL` | Yes | Public runtime URL. |
| `IRONLOOM_DISCORD_APPLICATION_ID` | Yes | Discord application ID used for server authorization. |
| `IRONLOOM_DISCORD_TOKEN` | Yes | Discord token or secret reference. |
| `IRONLOOM_DISCORD_PUBLIC_KEY` | Yes | Discord public key or secret reference. |
| `IRONLOOM_GITHUB_TOKEN` | Yes | GitHub token or secret reference. |
| `IRONLOOM_SONARCLOUD_TOKEN` | Yes | SonarCloud token or secret reference. |
| `IRONLOOM_SONARCLOUD_ORGANIZATION` | Yes | SonarCloud organization. |
| `IRONLOOM_SONARCLOUD_PROJECT_KEY` | Yes | SonarCloud project key. |
| `IRONLOOM_OPENAI_API_KEY` | One OpenAI method required | OpenAI API key. |
| `IRONLOOM_OPENAI_OAUTH_SESSION` | One OpenAI method required | OpenAI OAuth session reference. |

## Resolution Order

1. Environment variables.
2. Encrypted setup file at `${IRONLOOM_STATE_ROOT}/setup/config.enc.json`.
3. Missing runtime field error.

Empty required values fail closed.


The image builds the pinned Flutter web client and serves it from `/usr/share/ironloom/operator`. `runtime.operatorAssetsRoot` supplies `IRONLOOM_OPERATOR_ASSETS_ROOT`; omit the environment setting for an API-only service. The configured absolute directory and index must already exist and be readable; startup never creates them. Operator navigation uses `runtime.publicUrl`, including a deployment prefix and either root slash form. Asset GET/HEAD requests support MIME types and byte ranges without caching; missing files and unknown API routes return 404. SPA navigation returns the index. Canonical containment rejects traversal and symlink escapes. The runtime runs without root, added capabilities or a writable root filesystem; this does not qualify command namespaces, GPU execution, Mac behavior or real native relay enrollment.

The dependency parser distinguishes explicit external URLs from managed selection; an explicit empty URL is invalid and never falls back. Managed selection requires absolute `IRONLOOM_STATE_ROOT` and an encryption key; managed PostgreSQL additionally requires `IRONLOOM_MANAGED_DATABASE_ROOT`. Managed OpenFGA with external PostgreSQL requires its separate `IRONLOOM_OPENFGA_DATABASE_URL`. Optional absolute `IRONLOOM_POSTGRES_BIN_DIR` and `IRONLOOM_OPENFGA_BIN` override trusted installed executables; no binaries are downloaded. Fully external fresh initialization requires no local root, key or node identity. The service commands use this selected dependency lifecycle.

The `serve` and `initialize` commands now own the selected dependency lifetime. `Serve` requires existing managed state and never runs `initdb` or initializes schemas. Only explicit fresh `Initialize` may create a PostgreSQL cluster and initialize OpenFGA; The `initialize` command then initializes only a fresh Ironloom schema. Database-only initialization does not select or start OpenFGA. Encrypted credentials and private owner/control/consumer lock files persist through restart; OS lock leases belong to the current process and release when it exits. Managed PostgreSQL uses PostgreSQL 18 and separate application/OpenFGA roles and databases by default; managed OpenFGA uses pinned 1.23.0 on loopback. An explicitly selected external OpenFGA datastore may instead use a fresh separately owned schema: the initializer checks the selected namespace and rejects Ironloom/system or nonempty schemas without clearing unrelated data. External endpoint failure never falls back to managed services. Attachers never stop their owner; shutdown stops only exact newly spawned children when no other local or observed PostgreSQL consumers remain, preserving recovered or uncertain processes. These deterministic fixtures do not establish Mac, native relay or inference qualification. The pinned initializer accepts an explicit PostgreSQL URI `options=-c search_path=<schema>` selector; unsupported or ignored selectors fail closed.

For native full initialization, omit `IRONLOOM_DATABASE_URL` or explicitly select managed authorization storage with `IRONLOOM_OPENFGA_DATABASE_URL`. The existing external database-only initializer still needs only its database URL and installer token; it does not start OpenFGA. Before `serve` opens managed state, private state/database roots and writable project/model roots must be disjoint, including nested paths and existing symlink aliases. Startup creates no worker roots. Transport tasks and database pools close before managed dependency shutdown, including startup failure. Repeated initialization rejects the existing installation without resetting it. Provider/engine wiring, complete tool execution and final delivery remain in progress.
