# Runtime HTTP API

The authenticated service uses Tokio/Axum and the configured deployment base path. `ironloom serve` opens the selected existing PostgreSQL installation. `ironloom initialize` explicitly creates a fresh schema and one-time bootstrap token state; it rejects an existing schema. Neither storage errors nor restarts initialize replacement data.

Service login is separate from provider credentials. Login responses contain `AuthenticatedSession` JSON, set an HttpOnly `ironloom_session` cookie, and provide CSRF proof through `ironloom_csrf` and the `x-ironloom-csrf` response header. Authenticated mutations require that proof in the request header. Cookies use the deployment path, SameSite=Lax, and Secure on HTTPS. Cross-origin requests fail closed. OIDC callbacks additionally require the browser-bound one-time flow cookie.

| Method | Path | Contract / transport |
| --- | --- | --- |
| POST | `/api/v1/auth/register` | `LoginRequest`; initial `x-ironloom-setup-token`, later current administrator + CSRF |
| POST | `/api/v1/auth/local` | `LoginRequest` → `AuthenticatedSession` + cookies |
| GET | `/api/v1/auth/session` | Current `AuthenticatedSession`; no-store |
| POST | `/api/v1/auth/oidc/start` | `OidcStart` → authorization URL JSON + HttpOnly flow cookie |
| POST | `/api/v1/auth/oidc/callback` | `OidcCallback` → `AuthenticatedSession` + cookies |
| POST | `/api/v1/auth/bootstrap` | `BootstrapRedeem` → fixed `BootstrapState`; CSRF |
| POST | `/api/v1/auth/logout` | Revoke current session and clear cookies; CSRF |
| GET | `/healthz` | Process liveness, root path |
| GET | `/readyz` | Selected PostgreSQL and OpenFGA binding reachable; separate from execution setup, root path |

Required infrastructure: `IRONLOOM_DATABASE_URL`, `IRONLOOM_OPENFGA_URL`, `IRONLOOM_CONFIG_KEY` (base64, 32 bytes), `IRONLOOM_PUBLIC_URL`, and both download byte ceilings. `IRONLOOM_INSTALLER_TOKEN` is read only by explicit initialization. Optional `IRONLOOM_OPENFGA_TOKEN` protects the authorization endpoint. Optional `IRONLOOM_OIDC_CONNECTIONS` is a JSON array of `{id, issuer, client_id, client_secret, redirects}`; redirect IDs map to exact allowlisted callback URLs. No identity is inferred from email.

Role execution, model/source wiring and operator assets are still under implementation in the service lane. These auth routes are implemented; they are not a completed factory.


History paging now requires an explicit forward/backward direction, accepts an optional turn filter, and keeps each page oldest first at the requested event watermark. Session discovery requires `order=created_at` for native clients or `order=human_interaction` for dashboards. Empty, disabled or disjoint local device placements block execution readiness. Configuration/instruction and conversation catalog/snapshot/history HTTP routes use the shared authenticated backend; full runtime composition remains in progress.


The service now mounts configuration, instructions, conversation state/history and replayable SSE beneath the public deployment path. SSE requires `Last-Event-ID`; reader overflow emits `ironloom.error` and requires resynchronization. Disconnects and transport shutdown do not cancel execution. Set the stable `IRONLOOM_NODE_ID` and separate absolute `IRONLOOM_PROJECTS_ROOT` / `IRONLOOM_MODELS_ROOT`; Helm provides separate persistent claims. Adapter/sandbox registration, bundled dependency lifecycle and complete execution remain in progress.


Linux command containment now uses a dedicated helper, bubblewrap namespaces, explicit descriptor-bound writable paths and seccomp. Host paths and Git/service metadata are not writable; enforcement failures never run the command. Native Linux functional tests cover isolation, symlink rejection and descendant cleanup. The container installs bubblewrap/Git with UID/GID 1000. Full fenced workflow wiring, Alpine execution qualification and Mac/GPU work remain separate and unfinished.


Dispatch claims now bind the owning node, exact service instance and monotonic fence. Expired leases cannot renew or retry automatically; unresolved owned processes or external mutations block explicit recovery. The sandbox helper guards parent death before startup. Native tests pass, while this host’s default Docker policy denies namespace creation; container workers fail closed and remain unqualified. Full scheduler/workflow wiring is still in progress.


Lesson HTTP reads and edit/scope/delete commands now enforce current manage/share grants independently from source access. Deletion removes lesson content; authorized retries retain only a content-free identity marker. Current-state outbox recovery repairs interrupted grant publication without restoring older visibility. Workflow command execution remains in progress.

`GET /api/v1/projects?limit=100` returns live-authorized project metadata in human-interaction order, with an opaque `after` cursor. Unavailable mounts and remote owner nodes remain visible with `storage: unavailable`; catalog reads never create replacement directories. Git accessibility is checked without running hooks or inference. Project creation/source provisioning is still being implemented.

`POST /api/v1/commands` now supports durable budget edits as well as lesson management. Budget limits can be changed or disabled independently of plan approval. Accounting counters and unknown-usage state are read-only; currency changes are rejected while accounting exposure remains. Accepted budget edits atomically persist a snapshot event and actor-scoped receipt; replay does not create another event. Other execution commands remain under implementation.

Human input, steering and assignment controls now use the durable command route. A new input stores its original history item, turn, assignment, copied instructions and owning-node queue entry atomically. Replayed commands retain their original outcomes before mutable turn checks. Configured coordination uses the enabled orchestration role or the standard product manager; this adds no entrypoint setting or global readiness gate.

Snapshots expose nullable `pause_requested`: absent for no active assignment, false for no pending pause, true while a safe boundary is still pending. Pause confirmation and cancellation termination require quiescent persisted request/process/mutation/path records. Lease expiry, stream EOF and cancellation acceptance do not establish termination. Background confirmations preserve human-interaction ordering.

`GET /api/v1/assignments/{id}/instructions` returns authorized copied instructions and their applied/acknowledged revisions, independently of workspace availability. Template edits retain the explicit active-copy choice. Role inference, questions/approval execution, full tool/worktree dispatch and final runtime composition are still in progress.

Configuration adds `endpoints` (provider, API base, explicit dialect/billing, streaming/tools/usage support and effort labels) and `source_accounts` (host plus exactly one anonymous choice or credential reference). Both use `/api/v1/configuration`, inherit by scope, and replace the selected list only when supplied; an empty list clears it. Endpoint URLs reject embedded credentials, query strings, fragments and remote plaintext HTTP. Missing endpoints, incompatible billing or unsupported selected effort block remote-profile readiness without probing a provider. Downloads retain their selected source binding privately; runtime source/engine callback integration remains in progress.

Changing an effective credential destination requires `ReplaceCredential`, including inherited project profiles affected by an installation change. Ordinary execution checks `UseCredential`; a use-only grant cannot redirect a shared secret to another provider URL or source host.

Local profiles persist `local_binding`: immutable `inventory_id`, exact relative `weights`, optional `tokenizer`/`template`, and `options: EngineLoadOptions`. Missing local binding blocks readiness; runtime provenance comes from the selected verified inventory. No first-file, quantization, model, engine or placement fallback is permitted. `ModelFilesQuery` selects either an inventory ID or a complete host/repository/revision, with bounded metadata pages. The authenticated `GET /api/v1/models/files` endpoint now resolves pinned source metadata or verified inventory; metadata discovery alone does not verify an installation, and its public result contains file paths, optional byte counts, SHA-256 and checksum provenance, never transfer URLs. Kaggle archive weight choices come from extracted inventory.

Turn rollout positions and lifecycle outcomes now persist at their actual service event watermarks. Storage supports both directions, inclusive reverse anchors and exact bounded item-ID lookup in stored order; foreign, missing and future anchors fail. Assignment parent grants are projected before input/replay returns, retaining the durable recovery intent on failure. API-key endpoint readiness accepts declared nonstreaming normalization; eligible account endpoints still require streaming. Native callback composition remains pending.


`GET /api/v1/credentials` returns opaque metadata for credentials the authenticated operator can currently view, use or manage. `POST /api/v1/credentials` accepts `CredentialCommand` for private creation, replacement, explicit sharing/revocation and deletion, with CSRF, command replay and revision checks. Use, replace, share and delete grants remain separate; sharing view access does not grant use. Secret material is encrypted with its immutable owner/resource context and never appears in read responses, audit records or worker context. Deletion erases the secret and retains an identity tombstone. Interrupted grant writes recover from current locked metadata, so an older retry cannot restore a revoked share.

Native control callbacks retain the importing human’s existing service session and require its current, unrevoked authority. Import accepts the current protected ChatGPT registration (`auth_mode: chatgpt`, `tokens.access_token`, `refresh_token`, `id_token`, `account_id`, and `oauth_provenance.issuer`/`client_id`); API keys and unrelated authentication modes are rejected. Account and relay tokens remain encrypted and separate from inference credentials. Enable, disable, replacement and deletion advance the login generation, so stale callbacks cannot restore a retired connection. Deletion retains the generation tombstone. Runtime transport composition remains in progress; these callbacks do not establish a live enrollment or platform qualification.

OAuth refresh preserves the exact `Retry-After` value on HTTP 429 and reports transient HTTP 5xx as unavailable. Invalid grants and HTTP 401/403 remain authentication failures; none of these failures replaces the stored account.

HTTP 503 with `Retry-After` also preserves that exact deferral; other transient 5xx responses remain unavailable.

Native start checks model/provider/effort assertions inside the same durable project command transaction. An empty conversation has no selected role, so nonempty overrides are rejected. Reconnect retains the first command envelope for the human, request key and payload fingerprint; later snapshot revisions cannot rebuild it. Each replay rechecks current session and resource permissions. Native completion reads require the exact persisted terminal item event and history watermark: partial failed text is not completed, and tool results must match their original call and recorded success or failure.

Native relay and viewer callbacks use the same mapped service session and current enrollment-generation transaction lock. Relay sequences, chunk acknowledgments, subscription cursors and viewer positions survive restart; relay cursors remain distinct from service event watermarks. Delivery rechecks current resource grants. When view access is denied, that viewer’s queued transport backlog is retired without cancelling work, deleting conversation history or blocking unrelated streams. Prompt identifiers and compare-and-swap updates make retries idempotent. Detaching a viewer does not complete or stop an assignment. These deterministic callback checks do not qualify a live relay, the native client, macOS or real inference.


Trusted source callbacks use the current session, project, explicit source account and credential revision. Each request rechecks access and accepts credentials only for the selected official HTTPS host. Replacing or deleting a credential, changing its binding, or ending the session invalidates the captured callback; configured access failures never fall back to anonymous access.

GET `/api/v1/models/files` returns paged nonsecret metadata for one exact source revision or verified installation. Continuations bind the project, current account and credential/configuration revisions, selector, page size and complete file list; stale pages are rejected. Access is checked again after source I/O. Hugging Face verifies the returned commit, ModelScope requires a full commit ID, and Kaggle uses an exact numeric version. Unknown revision-specific licenses remain unknown. Kaggle archive contents become choices only after verified extraction. Installed file paths are relative to the exact installation root. The operator selects individual weights, tokenizer and template; explicit context, concurrency, draft, cache and accelerator options are preserved. Changing inventory clears prior file choices; unavailable or revoked access blocks binding save.


The owned response boundary persists the original inference/worker/turn scope before provider I/O, rechecks the configured role/profile, copied instructions and current grants, and drains output independently of viewers or an awaiting caller. Usage observations replace cumulative snapshots rather than adding them. Failure, foreign events and EOF retain uncertain ownership; a cancellation request is not stop confirmation. Questions and plan publication suspend and yield only quiescent execution. Answer and approval commands retain the original turn and exact revision; plan hashes are computed by the service over scope, assumptions, criteria, selected profiles and permissions. A revised plan clears prior approval, while replaying an old accepted command cannot approve it. Answering while paused does not resume work. Monetary budget edits remain independent from plan revision/approval. Complete role-tool scheduling and runtime composition remain in progress.

Focused role dialogs now persist their original brief, prepared request and correlated tool results. Each decision refreshes copied instructions, current authorized lessons and assignment answers; a child receives its focused brief and current plan rather than another role’s transcript. The typed `workflow` tool proposes questions, exact plan revisions, configured-role delegation and task outcomes. Durable call identities survive human waits and restart; only completed responses supply executable proposals. Writable child ownership requires exact approved scope/profile/permissions and rejects overlapping active paths. A role outcome does not complete the assignment or authorize delivery. Full scheduler, filesystem/command tools, final gates and runtime composition remain in progress.
