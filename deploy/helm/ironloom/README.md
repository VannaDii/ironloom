# Ironloom Helm Chart

The chart packages the Rust service and its built Flutter operator. By default it includes PostgreSQL 18.7 and OpenFGA 1.23.0, with separate PostgreSQL roles/databases for Ironloom and authorization data. The dependency images are pinned by digest. PostgreSQL and OpenFGA run as separate nonroot workloads, not inside the service process.

## Fresh installation

Provide `setup.existingSecret` with:

- `config-key`: the service's standard-base64 encoding of exactly 32 key bytes.
- `installer-token`: the one-time installer token used for initial administrator enrollment.

The chart creates and retains PostgreSQL credentials and an OpenFGA preshared token. Existing chart-owned Secrets are reused; missing keys fail rather than generating replacement credentials. `postgresql.existingSecret` can supply an existing Secret containing `postgres-password`, `ironloom-password`, `openfga-password`, `database-url` and `openfga-database-url`; the URLs must select the matching service, role and database. `openfga.existingSecret` can supply its preshared token through `openfga.tokenKey`.

On a fresh Helm install, `initialization.enabled=true` creates bounded, non-retrying initialization Jobs. Ironloom's `initialize` command rejects an initialized schema. The OpenFGA Job first requires an empty application database before invoking upstream's schema initializer (`migrate`); it never upgrades an existing schema. Initialization does not run during upgrades or pod restarts. A failed or uncertain initialization preserves state and fails visibly; do not delete persistent state or rerun initialization to bypass that failure.

The runtime starts against the selected installation. Its startup/readiness can fail while the fresh initialization Jobs finish. Subsequent startup never creates a replacement database. To connect an already initialized current-build installation, set `initialization.enabled=false`.

## Persistent roots and node identity

State, complete projects/Git/worktrees, models and PostgreSQL data use independent persistent volumes. Worktrees live inside the projects root; they are not `emptyDir` data. Only temporary files and PostgreSQL sockets use `emptyDir`.

This runtime workload represents one explicitly configured stable `runtime.nodeId`. It has one replica and a `Recreate` rollout. Additional nodes require their own stable identity and service enrollment; increasing replicas does not enroll a new node. The chart does not expose PostgreSQL or OpenFGA through the public application Service or Ingress.

## External services and OIDC

To use an external PostgreSQL server, set `postgresql.enabled=false` and provide `database.existingSecret`/`database.urlKey`. When the included OpenFGA service uses an external PostgreSQL server, also provide `openfga.database.existingSecret`/`urlKey` for its separately owned database.

To use an existing OpenFGA server, set `openfga.enabled=false`, configure `openfga.url`, and supply `openfga.existingSecret`/`tokenKey` when that server requires a token. No unavailable configured service falls back to a new local server.

OIDC connection JSON can be supplied through `authentication.oidcExistingSecret` and `oidcConnectionsKey`. Provider and source credentials are managed through the authenticated service; the chart does not inject retired Discord or provider-account environment settings.

## Operator assets and containment

The image sets `IRONLOOM_OPERATOR_ASSETS_ROOT=/usr/share/ironloom/operator`. The operator and API share `runtime.publicUrl`, including its path prefix. Missing configured assets fail startup; unknown API routes remain HTTP 404. Flutter resources are included in the image without a runtime CDN dependency.

The default runtime remains nonroot, drops capabilities, disallows privilege escalation and uses a read-only root filesystem. Required worker namespace/seccomp support remains a host requirement; the chart does not make unsupported execution run without containment. These packaging checks do not qualify GPU engines, macOS, real inference or a live native relay.

`networkPolicy.enabled=true` renders the optional application ingress policy for clusters with an enforcing CNI.

## Local checks

```sh
helm lint deploy/helm/ironloom
helm template ironloom deploy/helm/ironloom
```

## Opt-in K3s command runtime

[The K3s setup](../../k3s/README.md) supplies an additive containerd handler,
RuntimeClass and concrete Legion values overlay. Node installation/restart and
physical lifecycle qualification are separate from chart rendering.

`runtime.runtimeClassName` selects the already installed RuntimeClass.
`runtime.hostUsers` is omitted by default; the overlay sets it to `false`.
`runtime.securityContext` merges overrides into the runtime container's ordinary
security context, preserving its capability drop, nonroot identity and read-only
root. These overrides do not apply to initialization Jobs, PostgreSQL or OpenFGA.
`runtime.commandCgroupRoot` emits `IRONLOOM_COMMAND_CGROUP_ROOT` only when set.
Defaults do not opt workloads into writable cgroups or the proc/seccomp exceptions.
