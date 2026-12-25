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

Linux services and workers are deployed in containers, including k3s. A native Linux node is not required. Native macOS supports multiple local workers and optional remote workers; web and desktop clients connect to the container services.

Linux commands retain bubblewrap, namespaces, descriptor-bound writable paths and inner seccomp, with one precreated delegated cgroup v2 per operation. The supported container owner must enforce cleanup on service death, including before helper enrollment. Ordinary cancellation affects only its own operation. The default Docker/Helm settings and read-only cgroup mounts do not qualify this route. Container delegation, namespace permissions and owner-death behavior still require implementation and actual validation; a RuntimeClass name or writable path alone is insufficient. Do not use privileged containers, `CAP_SYS_ADMIN` or a host-wide writable cgroup mount. The container startup check requires stock Tini as PID 1 directly supervising Ironloom in the qualified private PID namespace, a private cgroup view, and an owned cgroup-v2 mount. Only then may startup create the fixed `/sys/fs/cgroup/commands` base selected by `IRONLOOM_COMMAND_CGROUP_ROOT`; it never creates arbitrary ancestor paths. The selected runtime must terminate the container when its main process exits. This local prerequisite check is not physical owner-death qualification. Recovery retains the original namespace, service identity, delegated root and scope identity; a replacement namespace, expired lease or missing Pod alone does not prove the old container stopped.

Linux file grants distinguish exact `write_files` from `write_directories` subtrees. Exact create/edit/remove/move uses native filesystem tools; commands receive only explicit directory mounts. Writable trees reject hard-link aliases and seccomp blocks new hard links. Durable path ownership remains until confirmed stop/reconciliation, including after lease expiry. Full runtime gateway composition is still in progress.

Mac commands use Seatbelt and the accepted best-effort cleanup policy. Exact helper/group/known-descendant cleanup and joined output may release that operation’s paths; missed or escaped descendants and supervisor-death cleanup remain explicit limitations. Payload results, cleanup and current workflow authority remain separate. Lease expiry never proves cleanup or permits automatic replay. Unsupported command infrastructure leaves administration and configuration usable.

The production Alpine target is unchanged. Development and full-workspace validation use Debian/GNU; platform-specific checks do not replace actual deployment qualification.

The k3s proposal is in `deploy/k3s/`. Its Helm overlay sets `runtime.runtimeClassName`, `runtime.hostUsers`, `runtime.securityContext` and `runtime.commandCgroupRoot`; these overrides apply only to the runtime Deployment, not database, authorization or initializer workloads. The default chart remains unchanged. Install only an explicitly qualified handler/node configuration; the proposal alone does not qualify execution.

## Ubuntu 24.04 and later hosts

Ubuntu blocks bubblewrap from creating a user namespace by default, so Linux commands cannot start. Load the profile that ships with Ironloom. It lets `/usr/bin/bwrap` create user namespaces; other programs are still refused when started directly. Any local user can still get a user namespace by running a program through bubblewrap.

```sh
sudo install -m 0644 deploy/apparmor/ironloom-bwrap /etc/apparmor.d/ironloom-bwrap
sudo apparmor_parser -r /etc/apparmor.d/ironloom-bwrap
```

If the profile cannot be loaded, the fallback is `sudo sysctl kernel.apparmor_restrict_unprivileged_userns=0`. It turns off this Ubuntu protection for the whole machine: any program run by any user may then create a user namespace. Prefer the profile.
