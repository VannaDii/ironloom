# Deployment

The packaged chart includes pinned PostgreSQL 18 and OpenFGA services. PostgreSQL uses separate application roles and databases for Ironloom and OpenFGA; database, service state, projects and models use distinct persistent volumes. Set `postgresql.enabled=false` with `database.existingSecret` / `database.urlKey` to select an external database. Set `openfga.enabled=false` with an explicit `openfga.url` and optional service-token secret to select external OpenFGA. Connection failures never select a replacement installation. Managed native dependency startup remains unfinished.

On a fresh Helm install, `initialization.enabled=true` creates one-shot initialization jobs. Ironloom initialization rejects an existing schema; the OpenFGA initializer requires an empty application database before its upstream schema initializer runs. Upgrades and pod restarts do not run these jobs. For an already initialized installation, set `initialization.enabled=false` and reopen its existing persistent data. Never reset data or remove persistent volumes to make initialization succeed. Initial bootstrap retains its sole authenticated administrator.

```mermaid
flowchart LR
  DB[(Fresh PostgreSQL)] --> Init[ironloom initialize]
  Init --> Service[ironloom serve]
  FGA[Configured OpenFGA] --> Service
  Service --> Account[Register and authenticate]
  Account --> Bootstrap[One-time bootstrap]
  Bootstrap --> Ready[Recover same-user initial grants]
```

The image builds the pinned Flutter web client and serves it from `/usr/share/ironloom/operator`. `runtime.operatorAssetsRoot` supplies `IRONLOOM_OPERATOR_ASSETS_ROOT`; omit the environment setting for an API-only service. The configured absolute directory and index must already exist and be readable; startup never creates them. Operator navigation uses `runtime.publicUrl`, including a deployment prefix and either root slash form. Asset GET/HEAD requests support MIME types and byte ranges without caching; missing files and unknown API routes return 404. SPA navigation returns the index. Canonical containment rejects traversal and symlink escapes. The runtime runs without root, added capabilities or a writable root filesystem; this does not qualify command namespaces, GPU execution, Mac behavior or real native relay enrollment.

Provide `IRONLOOM_CONFIG_KEY` through the existing setup secret: it is base64-encoded 32-byte key material. The installer token is consumed by initial authenticated bootstrap, not a reusable setup/admin password. Initial account provisioning uses the auth registration route. Service sessions remain separate from provider credentials. Configure `runtime.publicUrl` including its deployment base path, and explicit positive `download.maxFileBytes` / `download.maxTransferBytes`.

No deployment or inference qualification is performed by rendering the chart. Persistent project/model/database roots and their owners must remain distinct. Do not delete PVCs or reset an installation to work around connectivity or authentication failures.


The service now mounts configuration, instructions, conversation state/history and replayable SSE beneath the public deployment path. SSE requires `Last-Event-ID`; reader overflow emits `ironloom.error` and requires resynchronization. Disconnects and transport shutdown do not cancel execution. Set the stable `IRONLOOM_NODE_ID` and separate absolute `IRONLOOM_PROJECTS_ROOT` / `IRONLOOM_MODELS_ROOT`; Helm provides separate persistent claims. Adapter/sandbox registration and complete execution remain in progress.


Linux command containment now uses a dedicated helper, bubblewrap namespaces, explicit descriptor-bound writable paths and seccomp. Host paths and Git/service metadata are not writable; enforcement failures never run the command. Native Linux functional tests cover isolation, symlink rejection and descendant cleanup. The container installs bubblewrap/Git with UID/GID 1000. Full fenced workflow wiring, Alpine execution qualification and Mac/GPU work remain separate and unfinished.


Dispatch claims now bind the owning node, exact service instance and monotonic fence. Expired leases cannot renew or retry automatically; unresolved owned processes or external mutations block explicit recovery. The sandbox helper guards parent death before startup. Native tests pass, while this host’s default Docker policy denies namespace creation; container workers fail closed and remain unqualified. Full scheduler/workflow wiring is still in progress.

Linux file grants distinguish exact `write_files` from `write_directories` subtrees. Exact create/edit/remove/move uses native filesystem tools; commands receive only explicit directory mounts. Writable trees reject hard-link aliases and seccomp blocks new hard links. Durable path ownership remains until confirmed stop/reconciliation, including after lease expiry. Full runtime gateway composition is still in progress.

Linux command admission requires an externally supervised service and a narrowly writable delegated cgroup v2 subtree. The native systemd example is `deploy/systemd/ironloom.service`: set the literal `IRONLOOM_COMMAND_SYSTEMD_UNIT` and absolute `IRONLOOM_COMMAND_CGROUP_ROOT` together. The runtime must verify its actual unit/MainPID/cgroup membership, delegation, whole-unit stop, forced kill and finite stop policy before qualifying its production runner. Missing or mismatched supervision keeps commands unavailable while administration/configuration remain usable. A writable path or an empty-cgroup probe alone is not owner-death qualification. Unit shutdown covers the Ironloom service and its command subgroups, not separately managed PostgreSQL/OpenFGA. Ordinary command cancellation targets only its own subgroup.

The default Docker/Helm security settings do not provide writable cgroup delegation or qualify this lifecycle. A container route still needs a specifically supported init/runtime owner-death contract and only its own delegated writable subtree; do not use a privileged container, `CAP_SYS_ADMIN` or a host-wide writable cgroup mount. Docker Desktop’s Linux VM is part of that deployment boundary. The production Alpine target is unchanged; development and full-workspace validation use Debian/GNU.
