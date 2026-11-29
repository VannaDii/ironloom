# Ironloom

Ironloom is a Rust service for authorized engineering workflows through web and native remote-host control. GitHub remains the source of truth; SonarCloud supplies quality checks.

## Workspace

- `ironloom-runtime` composes authenticated HTTP/SSE, persistence and adapters.
- `ironloom-supervisor` owns configured role routing and worker dispatch rules.
- `ironloom-storage` owns PostgreSQL records, private encryption, managed dependencies and direct `.ironloom/` access.
- `ironloom-artifacts`, `ironloom-process-graph`, `ironloom-gates` and `ironloom-workers` preserve domain contracts and generic execution primitives.
- `apps/operator` and `packages/ironloom_client` provide the Flutter operator and shared Dart contracts.
- `site/guide-docs`, `docker/ironloom-runtime` and `deploy/helm/ironloom` contain documentation and packaging.

## Validation

```sh
cargo fmt --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
cargo run -p ironloom-schemas -- --check
cargo deny check
cargo audit
just scripts-test
npm run docs:build
helm lint deploy/helm/ironloom
helm template ironloom deploy/helm/ironloom
```

Or use the local gate shortcut:

```sh
just gates
```

## Runtime

Configure the selected PostgreSQL/OpenFGA dependencies and required service infrastructure, then initialize a fresh installation explicitly:

```sh
cargo run -p ironloom-runtime --bin ironloom -- initialize
cargo run -p ironloom-runtime --bin ironloom -- serve
```

See [configuration](site/guide-docs/api/configuration.md) and the [authenticated HTTP API](site/guide-docs/api/runtime-http.md). Existing installations are never reset or upgraded automatically. The installer token registers the first operator; project, credential and team configuration use authenticated factory APIs.

Discord control, thread bindings, the local setup form and static app generation are retired. There is no `/setup` route or encrypted setup-file fallback. Removing obsolete readers does not delete persistent files.

Complete command execution, canonical resource/engine admission, final dispatch, gates and delivery remain in progress. Scripted checks do not qualify native platforms or real inference. Hosted GitHub workflows remain disabled.

## Live External Probe

After binding real GitHub and SonarCloud credentials, run the external probe to verify source-of-truth repository reads, SonarCloud quality gate polling, and issue normalization:

```sh
IRONLOOM_GITHUB_REPOSITORY=VannaDii/ironloom just external-probe
```

The command requires only the four explicit GitHub/SonarCloud probe settings documented in [configuration](site/guide-docs/api/configuration.md) and prints a redacted JSON summary. These are not global provider or service-startup requirements.
Set `IRONLOOM_GITHUB_PULL_REQUEST_NUMBER` and `IRONLOOM_GITHUB_CHECK_REF` to include live pull request merge state and check-run reads in the summary.
When SonarCloud returns `NONE` because no project quality gate is associated, the probe evaluates the organization default gate against project measures and reports `passed` or `failed`.

## Deployment

Build the runtime image:

```sh
./scripts/docker-build-runtime.sh
```

Render the chart:

```sh
helm template ironloom deploy/helm/ironloom
```
