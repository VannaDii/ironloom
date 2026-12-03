# K3s command runtime

This opt-in configuration gives the Ironloom runtime container its own writable
cgroup-v2 hierarchy using stock containerd/runc. It preserves the default K3s
handler and other workloads. It does not mount the host cgroup tree into a pod.

These files are a reviewable setup candidate. No node template, runtime binary,
service, RuntimeClass or workload is installed by adding them to the repository.
Node installation and the required K3s restart need an approved maintenance window.
Physical command/cgroup and service-death qualification remain required.

## Node prerequisites

Use K3s with containerd's version-3 configuration and the per-handler
`cgroup_writable` feature (present in upstream containerd 2.1; absent in 2.0.4).
The selected stock runc must assign a private writable cgroup to the container's
process UID, including nonzero UID 1000. Released runc 1.2.6 and 1.3.4 contain this
behavior; these are source references, not frozen installation versions. Verify
the actual bundled executable and use a maintained compatible release.

Kubernetes user namespaces, private cgroup/PID namespaces and volume idmapping
must work on the selected node. The Legion namespace/proc launch succeeded with
`hostUsers: false` and the existing `legion-devspace` AppArmor profile. That test
did not establish writable delegation or command/service-death cleanup.

## Add the dedicated handler

`config-v3.toml.tmpl` extends K3s's base template and adds only
`ironloom-command`. Its `SystemdCgroup` value follows the node's existing K3s
configuration; it does not introduce a systemd service requirement for Ironloom.
The `BinaryName` uses K3s's standard bundled-runc path. Adjust that path when the
node uses a custom K3s data directory, after checking the actual executable.

After node-change approval, place the template at
`/var/lib/rancher/k3s/agent/etc/containerd/config-v3.toml.tmpl` only if no custom
template already exists. For an existing template, preserve its complete content
and add the dedicated handler stanza once; do not overwrite existing handlers or
add a second copy of the base configuration. Do not edit generated `config.toml`.
Restart the selected node's existing `k3s` or `k3s-agent` service in the approved
window so K3s renders the new configuration. This affects that node's container
runtime and must not be performed as an unattended chart hook.

Read back the rendered handler and actual bundled `runc --version`. Confirm the
container receives a private cgroup-v2 mount writable by UID 1000. Do not replace
a read-only failure with a host mount, privileged pod, root init container, custom
runtime wrapper or node-wide permission change.

## Bind only the runtime pod

`runtimeclass.yaml` selects the dedicated handler and limits scheduling to nodes
labeled `ironloom.dev/command-runtime=runc-cgroup-v2`. Install the RuntimeClass and
apply that label only to the nodes selected and qualified for this handler, after
approval. Other RuntimeClasses and the default runtime are unchanged.

`values-legion.yaml` is the concrete Legion overlay. It uses the existing local
AppArmor profile; it does not install or alter that profile. Other nodes need an
explicit equivalent approved profile. Its `runtime` settings apply only to the
Ironloom Deployment:

- UID/GID 1000, all capabilities dropped, no privilege escalation, read-only root.
- Private user namespace (`hostUsers: false`) and unmasked proc for bubblewrap's
  private proc mount; no host PID sharing or shared container PID namespace.
- The tested outer seccomp exception (`Unconfined`) and local AppArmor profile.
  Commands still receive Ironloom's own namespace and seccomp restrictions.
- `IRONLOOM_COMMAND_CGROUP_ROOT=/sys/fs/cgroup/commands`. Trusted runtime startup
  must validate its private container owner and create/check this single base
  before constructing the command runner. Configuration alone is not qualification.

The runtime uses the image's stock tini entrypoint, directly parenting Ironloom.
Do not replace it with a shell, sleep process, shared PID namespace or sidecar
supervisor. Original helper enrollment and command scopes stay inside that
container's delegated boundary. PostgreSQL, OpenFGA and initialization Jobs keep
the chart's ordinary runtime/security settings and remain outside command cleanup.
Service-account tokens and host mounts are not added.

Render locally before any approved installation:

```sh
helm lint deploy/helm/ironloom -f deploy/k3s/values-legion.yaml
helm template ironloom deploy/helm/ironloom -f deploy/k3s/values-legion.yaml
```

A successful render, namespace launch or empty-cgroup probe does not qualify
owner-death cleanup. Use the existing command lifecycle tests on the actual
handler, including original-scope cleanup and forced service/container death.
Do not admit commands while required runtime qualification fails. Administration
and setup remain available. No inference, model or device qualification is implied.

## Upstream contracts

- [K3s base-template extension](https://docs.k3s.io/advanced#base-template)
- [Containerd per-runtime cgroup settings](https://github.com/containerd/containerd/blob/main/docs/cri/config.md)
- [Released runc process-UID cgroup ownership](https://github.com/opencontainers/runc/blob/v1.3.4/libcontainer/specconv/spec_linux.go#L475-L514)
- [Kubernetes pod user namespaces](https://kubernetes.io/docs/concepts/workloads/pods/user-namespaces/)
